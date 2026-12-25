# Check test lanes defect hunt

Static reading only. The examples below are regression cases inferred from the code. I did not run the commands. Dependency observations refer to the locally installed source for nextest-runner 0.131.0, the version in Cargo.lock. Paths below are relative to src/check_cmd/ unless otherwise stated.

The most consequential problems are a green process-isolated lane with no executions, package selections that change between resolution and launch, runner bypass in nextest, and timeouts that disappear or reach sibling workers late.

## 1. An all-ignored isolated sweep passes without starting a test

**Claim.** docs/commands/check.md explicitly permits all-ignored units on serial and nextest and requires parallel and process-isolated lanes to refuse a selection with nothing to run. The diagnostic in isolate.rs makes the same promise.

**Path.** Give a process-isolated profile one integration test marked #[ignore], leave include_ignored off and use no filters. prepare/listing.rs keeps its name in selected and also puts it in ignored. In isolate.rs, run_isolated_sweep constructs cases from selected. plan_runnable clones all those cases and checks only whether the vector is empty. The launch loop skips the one case, leaving failed and ran both zero. The success branch records zero passed, one ignored and returns Ok(true). There is no missing expected execution to rescue the verdict. prepare_profile put the name in ignored_selected.

**Correction and check.** Partition the cases before deciding whether there is work. Keep the SKIP roll-call, but require a nonempty executing partition. Test the all-ignored example, a qualified skip removing the last ordinary case, and the same inputs with include_ignored enabled.

There is a second false pass in the same loop. run_one_isolated_test explicitly accepts TestResult::Ignored as a pass for a case it actually launched, prints PASS and increments the passed total by counting launches minus pre-launch skips. A custom harness can list an ordinary case and then report it ignored in a complete, successful suite. The runtime recorder excludes that terminal from observed executions. A complete claim can catch the discrepancy later, but the lane already reports a pass. Require Ok for the selected name and take its own duration, instead of completed.first().

## 2. A clustered short package option escapes the package-mode refusal

**Claim.** The Package mode section of docs/commands/check.test-lanes.md requires one package per resolution and rejects forwarded package selectors. Auto promotion also requires an unscoped whole-workspace selection.

**Path.** Use a package-mode entry for alpha and forward `-- -vp beta` to check in a workspace containing beta. In selection.rs, classify_cargo_args recognizes standalone -p and tokens beginning with -p. For -vp, cargo_short_cluster_takes_operand correctly consumes beta but the pair lands in Other. The attached form -vpbeta also lands in Other. Neither package_mode_selectors nor narrows_package_selection sees it. Both resolve_invocation_sweeps and direct_preflight consult that classification. The actual build retains the original tokens alongside -p alpha. Cargo sees verbose and a second package selection, so beta joins the resolution recorded as alpha. A bare auto parallel sweep can likewise get workspace promotion despite a package restriction.

**Correction and check.** Decode short clusters once, stopping at the first value-taking option and retaining that option's semantic class. Exercise -vp beta, -vpbeta and -vp=beta alongside -vF beta and -Fpkg/feature. Assert both the package-mode rejection and the promotion decision.

## 3. Target projection depends on the execution lane and where the selector was written

**Claim.** The same Package mode section says only selectors present in each package reach its prebuild. The parallel section promises the union of forwarded and configured targets. The exclude_tests documentation relies on stale positive tests names failing.

**Path.** Take two package resolutions, alpha with integration target left and beta with right. Configure tests = ["left", "right"]. prepare.rs uses resolution_selection and package_selectors on the direct path. On the serial path both build_serial and serial_lane.rs run_one_test_sweep call cargo_selection_args with TestLane, which appends the entire sweep's target list to each package. Cargo gets a nonexistent right for alpha and vice versa. Losing the partial serial inventory does not help because the actual launch repeats it. On a direct lane forwarding `-- --test left --test right` also fails. build_direct appends forwarded.cargo() unchanged to every resolution, and does not even load target metadata when only forwarded selectors exist.

The direct path has the reverse failure as well. Configure tests = ["left", "deleted"] with a working left. package_selectors drops deleted in every resolution. No Cargo invocation or positive selector check sees the stale name. filter_binaries uses any-match, and list_resolutions validates only negative exclusions. A partial parallel check can stay green after the selected target disappears. Compare the domain check before projection in src/test_cmd/plan.rs.

**Correction and check.** Resolve and validate each positive selector over the selection domain once, then project the union per resolution. Carry the resulting Cargo argv into inventory, verification and serial execution. Distinguish a resolution with no applicable targets from an unrestricted one so serial execution cannot accidentally run the defaults. Test disjoint integration targets, a lib plus a bin-only member, a stale sibling of a live selector, and an explicitly selected test = false target.

## 4. Independent package builds share one direct launch environment

**Claim.** The Direct execution and Package mode contracts require the Cargo launch environment for each binary under its own resolution. The ambiguity refusal in direct_runtime.rs applies when a build does not identify which build-script run belongs to the executable.

**Path.** In prepare.rs build_resolutions saves by_resolution, then merges the indexes. prepare_direct discards by_resolution and creates a single DirectRuntime. prepare_serial also lists against the merged index, even though it fingerprints each resolution separately. Let beta depend on alpha with a feature that alpha's own test build lacks. Have alpha's build script export a different rustc-env value for that feature. Each invocation can have exactly one answer for alpha. The merged index contains two, so DirectRuntime::envelope refuses alpha's harness as ambiguous. The resolution that disambiguated it was available at the merge.

Even without a conflict, all_linked_paths collects every resolution's link-search directories. Package mode deliberately shares an output root, so cargo_search_path's root check keeps unrelated directories from the other build. A test can load the other resolution's same-named shared library. The policy universe, built one resolution at a time, does not have that environment.

**Correction and check.** Own a runtime index and fingerprint per resolution, sharing only invariant metadata and the file digest cache. Use that index for listing and launch and compare it under the same resolution on rebuild. Swap two resolutions' link paths in a verification fixture. The current merged fingerprint cannot distinguish that swap.

## 5. Nextest can silently omit or replace a configured host runner

**Claim.** The nextest Division of labour section promises that Cargo's runner is honoured and a resolution failure stops the lane. Host runners retain their usual treatment under docs/brokkr.toml.sweeps.md.

**Path.** On an x86_64 GNU Linux host set CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER only in a nextest sweep's env, with no explicit target and no runner in the parent process or files. prepare/lane_env.rs resolves a host runner, but refuse_target_runner checks only the separate explicit target runner. nextest_lane.rs constructs TargetRunner from engine_cargo_configs. The generated file in nextest_lane/engine_config.rs puts the variable under [env]. In the pinned engine's src/target_runner.rs, PlatformRunner::find_config checks target tables and from_env reads std::env::var_os in the embedding process. A child [env] entry cannot affect that lookup. The engine launches directly even though the variable reaches the child.

There is also a precedence reversal. engine_cargo_configs passes discovered project files as CLI files. The engine's src/cargo_config/discovery.rs places those ahead of process environment. A committed host runner can therefore beat an inherited runner override that brokkr's own CargoLaunchConfig resolves first.

**Correction and check.** Give the engine an explicit runner resolved from the effective lane inputs, or refuse a mismatch before listing. Use distinct marker wrappers for file, parent and sweep settings and check both listing and execution. Include a missing sweep runner that must fail.

## 6. Complete nextest coverage runs a second set of listings outside the runner

**Claim.** The same runner guarantee covers the binaries nextest is supposed to wrap. The Direct execution reference requires a refusal before bypassing a configured runner. The independent policy universe is required for complete claims.

**Path.** Use a complete nextest lane with a host runner in .cargo/config.toml and no doctest obligation, for example a bin-only package. Even if the engine resolves the correct wrapper, CargoPreparer::universe invokes prepare/universe.rs list_universe, which creates DirectRuntime without direct_preflight. universe_from_binaries calls binary_list twice per harness, and binary_list launches the executable itself. Neither DirectRuntime::load_with_config nor envelope refuses a runner. This can fail a valid wrapped suite or enumerate a different universe if the wrapper supplies required state. A wrapper logging each launch will miss the two universe listings.

**Correction and check.** Preserve the independent, unfiltered universe but apply the same resolved runner to it. If that cannot be represented, refuse before executing any unwrapped harness. Test a harness that requires a marker provided by the runner during discovery.

## 7. A phase can finish after its deadline and erase the expiry

**Claim.** docs/commands/check.hygiene.md gives each phase a ceiling and makes expiry decisive. The reference describes expiry as surviving phase teardown.

**Path.** watchdog.rs wait_for_check_deadline parks for CHECK_CLOCK_POLL (one second). Suppose the last poll precedes the test deadline by 300 ms and the phase returns 100 ms after its 15 minutes, still within the whole-run limit. PhaseGuard::drop calls leave_phase, which clears the phase word whenever STOP_MASK is clear. It never samples the time. The next poll and seal_verdict have lost the deadline. Even a watchdog that has computed expiry can lose the compare_exchange to teardown and retry against an empty clock. enter_phase_with_clock can similarly replace a due clock, and finish disarms before clearing it. A delayed watchdog thread makes the lost interval longer than a poll.

**Correction and check.** Make phase close, replacement and final disarm evaluate the outgoing deadline in the same atomic transition that retires it. Preserve the expired phase and wake the watchdog. Use the existing injected timing approach to close immediately before, at and after expiry without an intervening poll, then enter another phase and seal. Only the first case should pass.

## 8. Cargo-threaded execution enables no-fail-fast without harness isolation

**Claim.** The No fail fast section of reference/check-internals.md explains why a shared stream must stop at the first failed harness. A crash leaves the previous suite's test clock live. docs/commands/check.test-lanes.md promises the fallback warning and removal of --no-fail-fast.

**Path.** Set test_threads = 2 on a plain partial profile. test_phase.rs chooses SerialShim::CargoThreaded. In serial_lane.rs this gives shim_host = None and ShimMode::Off, but also shim_reason = None. The latter enables automatic --no-fail-fast, preserves a caller's copy and suppresses the warning. If the first harness aborts after a start event, Cargo can start a second harness on the still-open stream. The reference's cross-harness attribution failure is reachable by ordinary configuration.

**Correction and check.** Tie the flag and warning to actual isolation. Test the rendered Cargo invocation for all three SerialShim variants with and without a forwarded flag. Exercise a crashing first harness and a second harness that records whether it started.

## 9. Parallel sibling cancellation waits for the timed-out worker's cleanup

**Claim.** Stopping per lane in docs/commands/check.hygiene.md says the first overrun stops queued work and running siblings see cancellation within one watchdog poll.

**Path.** In parallel.rs the only writer of aborted is the worker after run_one_binary returns with hung set. The reference passed to src/test_runner/run.rs is read by wait_child for cancellation. The deadline owner does not publish the lane abort there. Before the worker sets it, run_libtest must finish diagnosis, process teardown, drains and result collection. A sibling finishing during this interval can immediately dequeue and launch another binary while the timeout is already decided. A post-timeout error returning Err also bypasses the hung check entirely.

**Correction and check.** Publish cancellation from the first deadline decision, with the winning binary and cause retained separately for reporting. Keep the worker join for output. With budget two, hold the timed-out worker in cleanup, release the second worker and assert a third binary never launches. Also exercise a cleanup error after expiry.

## 10. The parallel scheduler orders dequeues, but admission can invert them

**Claim.** The allocation section of docs/brokkr.toml.sweeps.md promises largest-claim-first admission while the pool is whole.

**Path.** binary_timings.rs sorts correctly. In parallel.rs the queue mutex is released before Budget::acquire_until takes a different mutex. With budget four and test-count weights 9, 1, 1, 1 the claims are 3, 1, 1, 1. Deschedule the first worker after dequeue. Two one-slot workers can acquire first, blocking the largest claim. The semaphore in src/test_runner/budget.rs has no waiter ordering. Even without that initial race, a queue of small jobs can keep overtaking a blocked claimant.

**Correction and check.** Reserve slots and advance the queue in one scheduler decision. Test admission order with a barrier between reservation and worker execution. Distinguish admission order from OS scheduling after a reservation.

## 11. Timing history can overwrite valid, unexpired observations after a read failure

**Claim.** The parallel allocation and retention rules say an unobserved name survives until 30-day expiry and failed writes preserve the previous file.

**Path.** binary_timings.rs limits reads to 16 MiB but write_timings serializes and publishes without that limit. A valid accumulated store can grow beyond the reader's cap. On the next small filtered run, timings_record uses TimingHistory::read(...).or_empty(...), merges into an empty map and atomically replaces the large file with the small subset. All other entries disappear. A transient read error with a writable parent has the same effect. Atomic rename protects the replacement operation, not the read/merge decision.

**Correction and check.** Separate the allocation fallback from permission to replace history. Preserve an unreadable existing file and reject publication of a result the reader cannot consume, or use a store with incremental updates. Test crossing the byte limit followed by a one-name run and a read failure followed by a successful write opportunity.

## 12. The parallel log's build duration measures scheduling work

**Claim.** The parallel lane reference explicitly separates compile and fan-out times for tuning.

**Path.** run_parallel_sweep starts sweep_started after preparation and any rebuild in run_test_lane have returned. It samples build_elapsed after loading history, selecting names and allocating slots. report_runs labels this interval "built in". A cold minute-long build can therefore appear to have taken milliseconds. A slow timing-store read increases the alleged build time. The runtime recorder's separate prepare measurements do not feed this line.

**Correction and check.** Carry the measured build intervals with the lane or label this interval as allocation time and point to the prepare measurements. Keep warm-up, authoritative build and drift rebuild distinguishable. Delay only the build in a fixture and check which reported interval grows.

## Other observations

- **Runtime history after supersession.** phase.rs calls runtime_budget::inventory once with the original plan. LaneObservations::observe resets the test observations on LaneSuperseded, but the expected count in Measurements.lanes survives. test_phase.rs explicitly says the old inventory is unavailable and can prepare a replacement with a different count. History and describe_growth still use the old expected value alongside replacement observations. Mark expected unknown on supersession or supply the replacement count. A one-case plan replaced by two passing cases exposes this in check-history --details.
- **Loader paths containing equals signs.** artifacts.rs ArtifactStream::artifact strips everything through the first '=' from every linked_paths entry. A bare absolute link-search directory such as /work/target/debug/build/foo/out/lib=v2 becomes v2, which direct_runtime.rs then discards as outside the output root. Strip only a recognized search-kind prefix. Test both bare and native=-prefixed spellings of the same directory.
- **Nextest's empty listing has weaker evidence than the reference claims.** The reference's Which binaries are listed section says a custom harness without a valid listing fails cleanly on nextest too. The pinned engine's TestList::parse and parse_list_lines consume terse rows with no tally. Two successful silent --list invocations yield an empty list. With one built harness, no skipped binaries and no mismatches, LaneInventory::work returns Empty and run_nextest_sweep passes without starting the engine. This affects a partial run with a silent harness = false executable. Complete coverage has the separate stricter universe check. The terse protocol cannot distinguish genuine emptiness from silence. Require affirmative evidence for that ambiguous case or qualify the documented guarantee.
- **Nextest generated filenames.** docs/commands/check.test-lanes.md describes fixed nextest-synth.toml and nextest-sweep-env.toml files rewritten per run. GeneratedEngineConfig uses fresh PID and counter names and removes them after eager reads. Those fixed paths are unsuitable for inspecting a run.
- **Unreachable serialization warning.** For budget greater than one, two positive weights cannot each take the whole budget under allocate's proportional floor division. With no history the parallel caller has already removed empty name lists. With history every weight is at least one. The count cap only reduces claims. warn_serialized_claims therefore cannot diagnose actual serialization under ordinary inputs. Measuring overlap from the start and finish intervals would expose it, including the admission race above.
