# Bugs

Defects turned up by the hygiene hunt. Each entry says what the hunter traced; none has been verified.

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

## Check and test

## BUG-103 - Process scans can miss churning or out-of-view carriers

Sites: `src/process/table.rs`, `src/serve/carriers.rs`, `src/stray.rs`.
The snapshot now records failures and serve and the orphan reaper refuse on partial evidence. Other snapshot consumers stay best-effort (the stray reaper skips the completeness check), and process churn or carriers outside serve's visibility contract can still escape a scan.
Reported by: wave 1 fixer (lateral).

## BUG-007 - Build-error scan falls back to stderr text before Cargo's status record

Sites: `src/test_cmd/verdict.rs`, `src/test_cmd/display.rs`.
Doc-only runs now use Cargo's `build-finished` status. An unsuccessful exit with no build status, launch banner or test activity still classifies from stderr text, since Cargo can fail before emitting the record. The live stderr forwarder for doc-only runs still depends on launch banners and can suppress rustdoc diagnostics when no banner appears.
Reported by: test-runner.

## BUG-123 - Support-build inventory check and stderr-only loss

Sites: `src/test_cmd/plan.rs`, `src/test_runner/procgroup.rs`, `src/test_runner/run.rs`, `src/check_cmd/test_execution.rs`.
`check` now rejects malformed support-build artifact records, but the focused `brokkr test` caller still takes a plain vector. Losing stderr alone escapes typed completeness accounting, because the observation tap represents stdout and a separate capture status needs runner and accounting wiring (a comment at the drain says so). The serial `check` path detects a typed build failure but still writes a generic lane finish.
Reported by: wave 4 and 5 fixers (lateral).

## BUG-132 - Collector's unreadable-process count can include older processes

Sites: `src/lock/collector.rs`.
The holder-side sampler now cuts at the hold's start in raw ticks. When only the holder process's start is known, processes started between process start and hold start can count, and with neither start known, older processes can count too.
Reported by: wave 5 reviewer (lateral).

## BUG-148 - Parallel progress counts can go backward

Sites: `src/check_cmd/parallel.rs`, `src/lock/observe.rs`.
Two workers can publish progress out of order: one reads `done = 1`, pauses, and overwrites the `done = 2` its peer published, so `brokkr lock` briefly shows the count going backward.
Reported by: wave 10 fixer (lateral).

## BUG-153 - Acceptor panics and observation writes go unacknowledged

Sites: `src/test_runner/run.rs`, `src/test_runner/events.rs`.
`run.rs` discards harness acceptor thread panics. The observation sink returns no write acknowledgment, so emitting a doctest decline before replying fixes call order but cannot prove the journal write succeeded.
Reported by: wave 10 fixer (lateral).

## BUG-142 - A dangling symlink at the bench scratch path escapes the preview warning

Sites: `src/bench/runner/host.rs`.
The scratch probe follows symlinks and treats `NotFound` as clear, so a dangling symlink at the container path passes the preview.
Reported by: wave 9 fixer (lateral).

## Convention gates

## Cargo integration and launch

## BUG-023 - Injected lint allows can still lose to a later -D on fallback

Sites: `src/rustflags.rs`.
Test lint allows now go to the final matching cfg key when every target provably shares it. Unknown selectors, differing final keys and string-valued final keys keep the `cfg(all())` fallback, where a later `-D` can still win. Bench placement keeps its existing keys because the result-store validator accepts only those. Separately, Cargo skips cfg-table `rustdocflags` while brokkr models them as active.
Reported by: cargo-integration.

## BUG-037 - Some data and notice writes stay best-effort

Sites: `src/output/console.rs`, `src/main_parts/bootstrap.rs`.
Build, passthrough, history and results output now propagate write errors, and a failed run log closes and warns once. `--version` and `install --names` still use the best-effort writer and warn without changing exit status, and operator notices such as empty-result messages stay best-effort.
Reported by: launch-and-install, results-server-and-stores, config-cli-startup, host-fs-output.

## Lock, process and reservations

## BUG-143 - Queue listing reads a waiter record unbounded

Sites: `src/lock/queue.rs`.
Queue listing reads a contended regular waiter record to EOF with no size limit.
Reported by: wave 9 fixer (lateral).

## BUG-137 - Cgroup setup ends its mount search on some errors

Sites: `src/lock/cgroup.rs`.
Setup now tries other mounts of a verified parent after access and path errors, and counts distinct PIDs. Other entry errors and post-migration verification failures still end the search, and the alias probes are synchronous with unmeasured cost.
Reported by: wave 8 fixer (lateral).

## BUG-149 - Child start identity skips the namespace check, and the measure guide states a retired pipe limit

Sites: `src/lock/mod.rs`, `docs/commands/measure.md`.
`src/lock/mod.rs` captures a child's start identity by numeric PID without the namespace check the sidecar sampler now does. The measure guide describes a 16 MiB pipe limit for measurements, while the only live bench path spools both streams.
Reported by: wave 10 fixer (lateral).

## BUG-151 - Serve stop discards signal errors and can collide on a token

Sites: `src/serve.rs`.
Stop discards pidfd open and signal errors, and a full stop token can collide with another serve's name.
Reported by: wave 10 fixer (lateral).

## BUG-144 - Descendant signal errors and wide cgroup trees

Sites: `src/shutdown.rs`, `src/lock/cgroup.rs`.
The descendant sweep discards signal errors while counting deliveries, so they never reach hard kill's aggregate, and a child that reparents outside brokkr's tree before the second walk escapes both. The cgroup membership walk caps PID rows and depth but has no directory-count cap for a wide tree of empty groups.
Reported by: wave 9 fixers (lateral).

## Host and output

## BUG-128 - Physical-core count can undercount on multi-die packages

Sites: `src/cpu_topology.rs`.
The default physical-core counter keys on package and core id, so it undercounts when dies in one package reuse core ids.
Reported by: wave 5 fixer (lateral).

## Bench, stores and results

## BUG-139 - Distribution repair cannot reach files that already dropped the source

Sites: `src/db/migrate.rs`.
The v24 upgrade now restores the original fields when the stored values match the old zero fallback. A file that already dropped `runs.extra` keeps the zeros, since a stored zero can be a rounded wall; rows whose statistics differ from the fallback or whose preservation key is taken are left alone too.
Reported by: wave 8 fixer (lateral).

## BUG-145 - Old migrations and the sidecar index decoder lose rows quietly

Sites: `src/db/migrate.rs`, `src/db/sidecar.rs`.
The v2 hotpath importer recognises only reports with a `functions_timing` or `functions_alloc` key, so a threads-only report loses its summary. The v2 JSON migration drops row-decoding errors with `filter_map(Result::ok)`, skipping both `extra` and `metadata` for that row. The shared sidecar index decoder maps negative indices to zero in the clock-outlier and other evidence readers.
Reported by: wave 9 fixer (lateral).

## BUG-146 - Bench overlap validation runs after the suite

Sites: `src/bench/mod.rs`.
Overlap validation runs after suite execution, so a dual-purpose file can already have run as a test when the overlap is reported, and the check compares paths, missing hard-link aliases.
Reported by: wave 9 fixer (lateral).

## BUG-147 - Worktree completion collapses a HEAD read failure

Sites: `src/worktree.rs`, `build.rs`.
`complete_at` collapses any HEAD read failure into an incomplete slot, so a later clean status read can lead to stale replacement. The root `build.rs` has five Git reads outside the runtime supervisor.
Reported by: wave 9 fixer (lateral).

## Worktree, deps and crit

## BUG-152 - The publication fixture generator deletes its output tree, and host projection indexes twice

Sites: `scripts/publish-cycle-fixture.py`, `src/cargo/metadata.rs`.
The fixture generator recursively deletes an existing output directory. Host projection builds temporary and final graph indexes, revisiting target selectors.
Reported by: wave 10 fixer (lateral).

## Visual projects and datasets

## BUG-154 - Grouped visual children return truncated output quietly

Sites: `src/output/child.rs`.
`run_captured_in_group` returns only the captured streams and drops `output_cut` and the drain issues, so a litehtml or sluggrs child whose pipe stayed open past the drain grace returns truncated output with no sign of it.
Reported by: wave 10 reconciler (lateral).

## BUG-155 - Gate-only entries outside fixture lint can be unreachable silently

Sites: `src/check_cmd/check_plan.rs`.
`check --audit` now reports a gate-only `[[fixture_lint]]` no complete profile admits, but the same gap applies to `[member_check]`, `[[lint_sweep]]` and script checks with `when = "gate"`.
Reported by: wave 10 reconciler (lateral).

## BUG-150 - Prepare and extract write HTML in place

Sites: `scripts/litehtml-prepare/prepare.js`.
`prepare` and `html-extract` write directly to the destination, so an interruption during the final write can leave partial HTML. Reference publication already stages its output.
Reported by: wave 10 fixer (lateral).
