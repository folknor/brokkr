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

## BUG-156 - The watchdog reads process age by numeric PID

Sites: `src/check_cmd/watchdog.rs`.
The process-age helper says it reads `/proc/self/stat` but looks up the numeric PID, which an ancestor procfs can resolve to a different process.
Reported by: wave 11 fixer (lateral).

## BUG-157 - Listing and sluggrs drains lose failures

Sites: `src/sluggrs/cmd.rs`, `src/test_runner/procgroup.rs`, `src/check_cmd/binaries.rs`, `src/test_cmd/focused.rs`.
Sluggrs propagates capture errors out of the snapshot loop, so a drain fault aborts the run instead of recording one `ERROR` row. Direct listing drains discard read failures, so a reader can stop without flagging incomplete capture, and the drain cutoff in `join_drains` warns without naming harness or stream (labelled handles need `run.rs` and `harness_shim.rs` changed together). `run_listing` can return on a wait error before cancelling and joining its drains.
Reported by: wave 11 fixers (lateral).

## BUG-158 - Sidecar compare skips the second operand check, and a dangling scratch ancestor passes the preview

Sites: `src/sidecar_cmd/mod.rs`, `src/bench/runner/host.rs`.
If the first compare side resolves to no data, the handler returns before checking a malformed `/ITER/CHILD` suffix on the second. The bench scratch preview now catches a dangling container symlink but not a dangling ancestor of it.
Reported by: wave 11 fixers (lateral).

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

## BUG-159 - Publication cycles can hide an edge whose inherited declaration vanished

Sites: `src/deps/publish_cycle.rs`.
The check errors when a wildcard dev dependency is missing from the member manifest, but treats a missing inherited declaration in the workspace manifest as versionless, so a file changed after metadata collection can hide an edge.
Reported by: wave 11 fixer (lateral).

## BUG-160 - Host stamps and history Git reads can disagree in time

Sites: `src/bench/results/host.rs`, `src/history_cmd.rs`.
The separately sampled `fstrim.timer` stamp can still show a negative age. History reads HEAD and dirtiness separately after the command releases its guards, so a concurrent checkout can pair a commit with another tree's cleanliness.
Reported by: wave 11 fixer (lateral).

## BUG-161 - Cargo env evaluation drops stderr on deadline, and warm-up can lose the first diagnostic

Sites: `src/cargo_env.rs`, `src/check_cmd/prepare.rs`.
The evaluator's deadline branch discards captured stderr. Check's warm-up can capture the first diagnostic and drop it if shutdown arrives before the outcome is saved.
Reported by: wave 11 fixer (lateral).

## BUG-162 - Outline prepares its cache first and can mix install output into data

Sites: `src/litehtml/cmd.rs`, `src/main_parts/bootstrap.rs`.
`outline` prepares the Node cache before checking that its input exists, and startup omits it from stdout reservation, so a cold-cache install message can interleave with outline data.
Reported by: wave 11 fixer (lateral).

## BUG-163 - Leftover cgroup sweep and leaderless kills are only partly bounded

Sites: `src/lock/cgroup.rs`, `src/lock_cmd.rs`, `src/serve/supervisor.rs`.
`sweep_leftovers` has its own depth limit and no width limit. `kill_leaderless_group` takes two `/proc` snapshots per candidate group and discards member pidfd-open failures. The serve supervisor's every-ending group-kill comment omits its wait-error branch, which kills only the direct child.
Reported by: wave 11 fixer (lateral).

## BUG-151 - Serve stop discards signal errors and can collide on a token

Sites: `src/serve.rs`.
Stop discards pidfd open and signal errors, and a full stop token can collide with another serve's name.
Reported by: wave 10 fixer (lateral).

## BUG-144 - Descendant signal errors and wide cgroup trees

Sites: `src/shutdown.rs`, `src/lock/cgroup.rs`.
Hard kill now keeps descendant identities through reparenting, reports signal errors and the cgroup walk budgets 4,096 directories. A process that leaves before any census sees it can still escape unless the group-and-launch-token sweep finds it, and the check watchdog still reports only a best-effort count.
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

## BUG-147 - The build script's Git reads run unsupervised

Sites: `build.rs`.
Worktree completion now stops on a HEAD read failure. The root `build.rs` still makes five direct Git reads (short HEAD, status, absolute and common Git dir, symbolic HEAD) because the runtime supervisor doesn't exist while Cargo builds it.
Enforcement: a shared capture core Cargo can compile independently, with one Git budget and bounded draining.
Reported by: wave 9 fixer (lateral).

## Worktree, deps and crit

## BUG-152 - The publication fixture generator deletes its output tree, and host projection indexes twice

Sites: `scripts/publish-cycle-fixture.py`, `src/cargo/metadata.rs`.
The fixture generator recursively deletes an existing output directory. Host projection builds temporary and final graph indexes, revisiting target selectors.
Reported by: wave 10 fixer (lateral).

## Visual projects and datasets

## BUG-155 - Gate-only entries outside fixture lint can be unreachable silently

Sites: `src/check_cmd/check_plan.rs`.
`check --audit` now reports a gate-only `[[fixture_lint]]` no complete profile admits, but the same gap applies to `[member_check]`, `[[lint_sweep]]` and script checks with `when = "gate"`.
Reported by: wave 10 reconciler (lateral).

## BUG-150 - Prepare and extract write HTML in place

Sites: `scripts/litehtml-prepare/prepare.js`.
`prepare` and `html-extract` write directly to the destination, so an interruption during the final write can leave partial HTML. Reference publication already stages its output.
Reported by: wave 10 fixer (lateral).
