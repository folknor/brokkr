# Check core defect hunt

Static reading only. The cases below are proposed regression tests. I did not run brokkr or Cargo. Paths under `check_cmd/` are relative to `src/`. I followed the selection and accounting contracts into the lane code where the consumer decides whether the contract holds.

## 1. A complete check can miss newly enabled doctests

**High.** The doctests section of `docs/brokkr.toml.sweeps.md` requires a pass for every non-curated tested build reaching a doctested library. Invocation selection in `reference/check-internals.md` explicitly allows a pre-clippy script to edit the workspace manifest.

Start with one workspace library, a passing unit test, a failing documentation example and `[lib] doctest = false`. Use one ordinary workspace sweep in a complete profile, no configured doc-only lane and no quarantine. Have a passing pre-clippy script enable doctests in the manifest. This can be a root manifest edit, so this example does not depend on a metadata cache miss being overlooked.

- `check_plan::plan_check` derives zero carriers from the initial metadata. It discards even the workspace obligation by filtering `ambient_doc_metadata` into `workspace_doctests` based on the initial `any_doctestable()`.
- After the script, `phase::cmd_check` calls `CheckPlan::doc_refusal`. With no saved obligation it returns immediately. Even when called, the supplied fresh check asks only whether the defaults cover the workspace. It never compares the builds that now owe doctests with the carriers in the plan.
- Complete mode turns off inline doctests. `selection::serial_target_args` supplies `--tests`. Preparation computes required rustdoc streams for existing carriers. Reconciliation iterates only the planned carriers. With none, the carrier condition in `Reconciliation::green` succeeds.

The check can therefore say complete on the new tree without running the failing example. A pre-test edit is later still. The same issue can hide behind an existing workspace carrier if a second package-scoped feature build acquires an obligation.

Member edits have a second source of stale evidence. `cargo::metadata::ProbeContext::metadata_inputs` tracks ancestor manifests, not child manifests or newly discovered targets. The comment on `metadata::load` explicitly directs callers to `load_fresh` after such changes. Both `prepare/doc_facts.rs::workspace_doc_metadata` and `build::project_info` use `load`. A second call with the same key need not observe a changed member at all.

Revalidate the facts behind the plan after scripts, including the per-environment selection and doctest obligations. Refuse a changed plan with a rerun diagnostic if the necessary phases have already passed. Merely checking default membership again will miss this example.

## 2. Clustered Cargo package flags escape package mode

**High for scoped checks.** Package mode in `docs/commands/check.test-lanes.md` requires exactly one package per invocation and refuses forwarded package selectors. Complete profiles already refuse all trailing arguments.

Take a serial package-mode sweep selecting `a`, with another member `b`. Compare `check -- -p b` with `check -- -vp b` and `check -- -vpb`. In `selection::classify_cargo_args`, only a leading `-p` or a long package option creates a package argument. The helper `cargo_short_cluster_takes_operand` even recognizes the final p in `-vp`, but the caller stores both tokens as `Other`. The attached form also becomes `Other`.

Consequently `package_mode_selectors` is empty, `reject_forwarded_package_selectors` succeeds and the original cluster reaches both `prepare::build_serial` and `serial_lane::run_one_test_sweep` alongside the planned `-p a`. Cargo's verbose flag and second package flag produce the very multi-package invocation the refusal exists to prevent. The plan still calls the resolution a. The same misclassification leaves `narrows_package_selection` false when deciding whether to promote a bare parallel sweep to workspace unification.

Have the short-option parser return the first value-taking option's identity as well as its operand boundary. Test both spellings and a negative control such as `-vFpkg/feat`, where p belongs to the operand.

## 3. Separate package builds share one direct launch environment

**High.** Package mode promises the individual package graph at run time. Direct execution in `reference/check-internals.md` promises Cargo's loader path for each binary.

In a parallel package-mode sweep over unrelated packages a and b, let each build script emit a different native link-search directory below its own OUT_DIR. Both are under the same isolated profile output root. The two Cargo commands each report only their own directory. The prepared direct launches include both.

`prepare::build_resolutions` retains the indexes by resolution but also calls `BuildRuntimeIndex::merge` on all of them. `prepare_direct` discards the per-resolution indexes and constructs one `DirectRuntime` from the union. `artifacts::BuildRuntimeIndex::all_linked_paths` sorts paths across all packages. `direct_runtime::cargo_search_path` filters by output root, which is deliberately shared here. Both listing and execution use that runtime. A test inspecting its loader path can see this directly. Two builds supplying different versions of a library with the same filename can load the wrong one.

The same merge can produce a false refusal. Let a also depend on b with different features from b's own resolution, and let b emit a feature-dependent `rustc-env` value. The two runs for b are distinguishable by Cargo invocation. After the merge, `DirectRuntime::envelope` sees conflicting values for one package ID and refuses b's own test binary as ambiguous.

Carry the per-resolution index through listing, execution and drift verification. Retain the ambiguity check within each invocation. Test that reversing package order leaves each binary with the envelope from its own build.

## 4. Rustdoc stamps the ambient target directory for a shared sweep with a different target root

**High for freshness correctness.** The rustdoc command documentation and Doc unit freshness in `reference/check-internals.md` place stamps in the sweep's own doc directory.

Use a shared sweep with a distinct Cargo home whose config sets `build.target-dir`, or use `CARGO_BUILD_TARGET_DIR` with no higher-priority setting. These inputs are supported by `build_purpose::environment::check_target_base`. The scheduler calls it via `concurrency::target_dir_key_with_env`. The job discards that answer. In `diagnostics::run_per_build_shape`, the optional directory passed to the worker is always the ambient metadata directory when any lane is isolated. Otherwise it is absent. On success `run_one_diagnostic_cargo` takes either that ambient directory for a shared lane or queries `build::project_info` again without the sweep env.

With lint-only rustdoc and a non-fresh doc artifact reporting empty filenames, `rustdoc_check::stamp_outputs` consequently infers a path under the wrong root. If that root exists it can create or touch another build's page. A reported path under the real root can instead be ignored because it is outside the supplied root. The actual unit stays dirty. Two separately scheduled directories can also have workers stamping the same ambient directory. This case needs neither host proc macros nor an ambient target triple, the uncertainties already documented for inference.

Resolve the effective output root once per job, independently of whether scheduling is serial. Keep the original path for stamping and use the canonical key for grouping. If the real root is unknown, skip the optional stamp with a warning. Test both the empty and explicit filenames cases with a sentinel page in the ambient root.

## 5. Serial package-mode target selectors are never projected

**Medium.** Package mode in `docs/commands/check.test-lanes.md` says a named test or library selector reaches only a resolution that has that target. Use ordinary serial execution, `packages = ["a", "b"]`, `feature_unification = "package"` and `tests = ["a_cli", "b_cli"]`, each target present only in the corresponding package.

`selection::cargo_selection_args` with `TestLane` appends all of `sweep.lane_filters().cargo_args()`. Both `prepare::build_serial` and the serial execution call use that mode for every resolution. Cargo receives both integration targets for a and rejects b_cli. The direct build has a separate `resolution_selection` that projects configured selectors, but even there forwarded selectors are appended verbatim after projection. A forwarded `--test a_cli` can therefore fail on b as well.

Put effective target selection on the resolution request, including a distinct case for a resolution selecting no runnable targets. Preserve the no-widening rule when Cargo would otherwise default to all tests. Exercise the two-target example on serial and direct lanes, plus a bin-only sibling and a forwarded library selector.

## 6. Phase expiry can disappear between polls

**Medium.** Time ceilings in `docs/commands/check.hygiene.md` give each phase its own bound and assign exit 124 to a ceiling stop.

`watchdog::wait_for_check_deadline` polls at one-second intervals. Suppose a phase has 100 ms left at a poll and finishes 200 ms later. `PhaseGuard::drop` calls `CheckRun::leave_phase`, which clears the clock when no expiry bit has been published. It never checks the time. The next poll sees an empty clock or a new phase. Even the final foreground `seal_verdict` can only recover a still-visible deadline. A check below its whole-run ceiling can pass despite the phase overrun. Worker starvation extends the window beyond one poll.

The standalone Clippy path also reads only `watchdog_fired()`, then prints its result while the worker is still armed. A worker publishing expiry during that output can print a ceiling failure alongside a clean verdict. Drop calls `finish` and discards the published deadline. The early returns during planning bypass the check entirely. The command also lacks the final cooperative shutdown sample used by `cmd_check` and `test_cmd::run`, so a signal after the last child returns can leave a clean result.

Close or replace a phase atomically with an expiry check against its outgoing clock. Seal the standalone verdict on every return path before result output. Test with the existing injected clock, including a deadline crossed between polls and a worker publishing as the foreground finishes.

## 7. Failed tests move the coverage audit outside its clock

**Medium.** The coverage phase has a five-minute ceiling and a phase wall in runtime history. In `phase::finish_build_phases`, a complete run with green tests executes the audit under `in_phase(Phase::Coverage)`. When a test failed, the same closure runs directly after the test phase guard has dropped. It still replays the journal twice, reconciles, classifies policy, builds continuation and prints the worksheets. It has only the whole-run bound, no coverage timer or phase activity, and no coverage phase start in the log. A large failed gate can spend substantially more than five minutes here.

Use the same phase scope on both paths while preserving the original failure for an ordinary completed audit. Test a red lane with a slow replay and verify the phase clock, history row and deadline attribution.

This matters for scale. In `accounting/reconcile.rs::reconcile_records` each expected execution collects all matching streams by scanning every stream, even for an already resolved passing terminal. Process isolation can give N tests N streams and quadratic work. Index by lane, resolution, binary and optional single-test name once, and defer fallback queries until the terminal lookup fails. This is a reading of the cost, not a benchmark.

## 8. A later stop rewrites earlier stream evidence

**Medium.** Termination rules and Anomalies in `reference/check-internals.md` distinguish what killed an execution from what prevented later starts. An unexplained EOF with an open suite is an anomaly.

Consider a harness that starts a test and exits by signal with its suite open. Its stream records EOF, the process exit and no kill. Later the run stops, for example when a deadline hits while processing the failed run. A watchdog marker can even add that stop immediately before the journal close. In `reconcile_records` the missing-closure and unclean-exit passes treat *any* run termination or matching lane termination as an explanation, regardless of its position relative to EOF. The started-without-terminal branch likewise selects `wider()` ahead of the stream's read error, truncation or signal. The earlier crash can turn into an interruption attributed to the later deadline. A one-test crash can move from failed to unresolved. A later stop can also suppress the anomaly for a harness that exited badly after reporting every test green.

The carrier logic already snapshots stop state at lane finish. Preserve the corresponding ordering for streams and executions, preferring recorded stream kills and facts at exit. Replay the same failed stream with and without a subsequent run stop. Its original cause and anomalies should agree, while later queued work should reflect the stop.

## 9. An early prepare error drops the three promised JSON blocks

**Medium.** Summary objects in `docs/commands/check.test-lanes.md` explicitly requires all three blocks whenever prepare ran, including on a failed gate. The hygiene page says a prepare ceiling leaves an incomplete plan.

A complete run can pass Clippy and then have a pre-test script leave the root manifest unreadable to Cargo. `run_build_phases` enters prepare, logs the phase and starts its timer. The initial `build::project_info(...)?` in `run_prepare_phase` returns early. Another path is a background check failure at `a.background.join(console)?` after the preparation builds. Neither reaches `prepare_profile`. The outer question mark skips `finish_build_phases`, the sole path to `RunReport::record_accounting`. `verdict::check_summary` serializes three nulls. The first case can therefore have `failed_phase = "prepare"` and the same missing evidence as a run that never started preparation.

Create an incomplete preparation result at phase entry and finalize it on operational failures as well as listing failures. Preserve the actual error and distinguish unavailable evidence from an empty successful plan. Cover the metadata error and the background join separately since the latter is ultimately attributed to script_check.

## 10. The reach ledger counts work cancelled before invocation

**Medium.** The schema-2 sweeps field and Reached sweeps in `reference/check-internals.md` count sweeps that started work, including a failed attempt.

In `concurrency::run_grouped`, a chain observing shutdown before calling `work` pushes `Err(Interrupted)` for its next job and breaks. Saving that result sets the slot to Some. `diagnostics::run_per_build_shape` credits every Some slot before propagating the interruption. Interrupt a serial chain between jobs, or hold a second worker off CPU until the first receives a stop. A sweep whose closure never ran is credited. With several chains this can add one phantom sweep per chain.

Carry cancellation separately from attempted job results, or mark reach at closure entry. Check the trailer against a list of actual closure entries, including a closure that itself returns Interrupted.

## 11. The missing-bin waiver accepts unrelated stderr

**Medium.** Member check's zero-target refusal in `docs/commands/check.test-lanes.md` requires Cargo's own named required-features refusal and says anything else fails closed.

`member_check::probe_missing_bin` accepts any failed process with no parsed stdout errors and the two independent stderr substrings `requires the features` and the backtick-quoted bin name. No Cargo error header, target kind, common block or normal exit is required. A tool emitting a warning mentioning the bin and a separate message about a feature requirement, then failing for another reason, is enough. For a deterministic fixture, supply a successful initial stream with a library but no bin, then a failing probe with stderr lines "warning: inspecting `tool`" and "error: helper requires the features database". This returns Ineligible. The library keeps the all-waived check from firing, so the phase can go green without proving why tool was absent.

Recognize the specific Cargo refusal as one diagnostic, with the expected bin in its target position, and reject unrelated failure endings. Include a genuine required-features case and the two-line counterexample. Separately, `member_counts` counts every declared expected bin even after waivers. A library and one waived bin still produce an ok summary counting one bin. When all members are skipped by configuration, the empty admission line blames `-p` even when none was supplied.

## 12. Two output paths misstate what ran

**Low.** Usage in `docs/commands/check.md` reserves the zero-test spot-check warning for hand-typed package scope. `report::EmptyUnit::of` uses `resolution.is_some() || matches!(selection, Selection::Override { .. })`. A configured package-mode serial sweep with an empty lib harness passes a resolution and `Selection::Explicit`, so it warns on an unscoped run. The fixed text also claims Clippy passed when a partial profile skipped Clippy, and says doctests are excluded even when they were enabled. Use selection provenance and actual phase facts. Test an unscoped package-mode sweep and a scoped partial profile skipping Clippy.

The failures section promises each failing sweep's shape and command. `run_one_diagnostic_cargo` can propagate a spawn error before creating a SweepResult. `run_one_clippy` calls `Reporter::failed_invocation`, which does nothing for check, and the rustdoc closure has no equivalent. `diagnostic_job_error` adds a label and resolution, without the command. In default check output the earlier command went only to the log. On standalone Clippy, a package-mode replay with one clean and one linting package also loses the clean package's command. `command_after_success` runs only if the entire phase passed, and failure rendering selects only failed results. Keep each attempted command with its outcome and apply the reporter policy per invocation.

## 13. Quarantine specificity and reporting disagree with the guides

**Medium for overlapping entries.** Policy coverage in `docs/commands/check.test-lanes.md` says the most specific match gets the pair so a narrower entry cannot be starved. Give a and b one non-ignored unselected test each named `tests::roundtrip`. Declare a global pattern `roundtrip` first, then the same pattern scoped to a. Each entry has a distinct issue. The second matches a strict subset of the first. `coverage::classify` filters by package but ranks solely by pattern length and reverse declaration index. It gives both pairs to the global entry and fails the scoped one as stale. Reversing declaration order passes. The source comment explicitly defines that tie rule, which misses the additional specificity supplied by package scope. Test both orders and distinguish identical predicates from strict containment.

There is also a documentation conflict independent of overlap. The quarantine section of `docs/brokkr.toml.sweeps.md` promises per-entry counts on every complete run. `quarantine_breakdown` deliberately aggregates by issue, as described in the test-lanes guide. Two patterns for one issue can exchange counts invisibly. The JSON block contains just the total. Align the configuration guide with the implemented issue-level reporting.

## 14. Workspace-wide Clippy is overstated in the sweep guide

**Documentation.** The `test_exclude_packages` description in `docs/brokkr.toml.sweeps.md` says Clippy still runs workspace-wide. `Selection::configured` returns Bare outside the test phase when packages is empty. No workspace flag is emitted. In a workspace with default members a and b, another member c and a test exclusion of b, tests select a and c but Clippy selects only a. An independent c can be tested without being linted. The same default-members qualification is missing in the virtual-workspace description of `docs/commands/clippy.md`. The check command guide and reference describe the actual bare selection correctly. Correct the wording without changing existing sweep semantics.
