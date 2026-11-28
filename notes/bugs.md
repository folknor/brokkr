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

## BUG-134 - Results-server tests clear a shared scratch path

Sites: `src/bin/results_server/tests.rs`.
The standalone results-server tests have their own scratch allocator that recursively clears a shared `target/test-tmp/results-server`, so two concurrent test processes can delete each other's files. The main crate's allocator now claims a private per-process root.
Reported by: wave 8 fixer (lateral).

## Convention gates

## BUG-125 - Fixture lock stability is checked per batch, not per variant

Sites: `src/check_cmd/fixture_lint/mod.rs`.
The lock bytes are compared before and after the whole variant batch, so a change that one variant makes and a later variant reverts escapes detection. The docs now describe the batch-level check.
Reported by: wave 5 fixers (lateral).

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

## BUG-135 - Hard kill reports a signal failure twice

Sites: `src/lock_cmd.rs`.
Hard kill warns at once for each signal failure and then repeats the same details in its final aggregate.
Reported by: wave 8 fixer (lateral).

## BUG-136 - Queue tickets with an unpadded sequence escape cleanup

Sites: `src/lock/queue.rs`.
The queue scanner accepts sequence numbers in spellings the remover cannot reconstruct, so a ticket with an unpadded sequence can be indexed while cleanup targets the zero-padded name.
Reported by: wave 8 fixer (lateral).

## BUG-137 - Cgroup mount selection and membership counts

Sites: `src/lock/cgroup.rs`.
Mount selection stops at the first verified parent even if creating or migrating into the group then fails, rather than trying the next candidate. The membership count can include duplicate PIDs during migration or PID reuse, which `cgroup.procs` permits.
Reported by: wave 8 fixer (lateral).

## BUG-138 - Lease store rename and record reader

Sites: `src/reservations/store.rs`.
The lease store's plain rename can replace a final lock on an exact token collision. Its JSON record reader follows links and reads with no size bound.
Reported by: wave 8 fixer (lateral).

## BUG-127 - Lock activity and stray reaping edges

Sites: `src/lock/observe.rs`, `src/stray.rs`.
The activity table silently drops opens above 512. A concurrent stray reap can select a lock-free reader's Cargo metadata call outside its protected process tree.
Reported by: wave 5 fixers (lateral).

## Host and output

## BUG-128 - Physical-core count can undercount on multi-die packages

Sites: `src/cpu_topology.rs`.
The default physical-core counter keys on package and core id, so it undercounts when dies in one package reuse core ids.
Reported by: wave 5 fixer (lateral).

## Bench, stores and results

## BUG-077 - Sidecar --run all can miss flagged runs on an understated count

Sites: `src/sidecar_cmd/mod.rs`, `src/db/sidecar.rs`.
`--run all` now names each flagged run within the declared session count. If no declared index accounts for the loss flag, brokkr warns for the session, and an understated count can omit flagged indices when another flagged run falls within it. A single query over stored indices would need a change to the run-store facade.
Reported by: results-server-and-stores.

## BUG-139 - Distribution migration zeroes malformed fields, and the hotpath reader skips summary-only reports

Sites: `src/db/migrate.rs`, `src/db/query.rs`.
The v2 distribution migration can substitute zero for any of five malformed numeric fields. The typed hotpath reader skips summary-only reports when both the function and thread tables are empty.
Reported by: wave 8 fixer (lateral).

## BUG-140 - Contract runs refreeze the bench, and standalone bench --test lacks the library path

Sites: `src/bench/runner/contract/mod.rs`, `src/bench/runner/mod.rs`, `src/check_cmd/conventions.rs`.
Each contract `run(spec)` freezes the bench and its library anew. With only `bench_tests` and `bench_lib` configured, standalone `bench --test` lacks the library path that the check phase uses for overlap diagnostics.
Reported by: wave 8 fixer (lateral).

## Worktree, deps and crit

## BUG-130 - Focus merges routes through same-named packages from different sources

Sites: `src/cargo/metadata.rs`, `src/deps/focus.rs`.
Focus deduplicates by rendered name and version, so distinct package-id routes collapse into one displayed chain when packages from different sources share a name and version.
Reported by: wave 5 fixer (lateral).

## Visual projects and datasets

## BUG-088 - Sluggrs first approval can read as absent before confirmation

Sites: `src/sluggrs/cmd.rs`, `src/sluggrs/db.rs`.
Publication is now recorded when `visual` reads a valid embedded approval, and later deletion reports `ERROR`. A first approved PNG that disappears before confirmation or observation still reads as absent (confirming before the rename would misclassify interrupted approvals), and old run completion stays unknown because those records lack the evidence.
Reported by: visual-projects.

## BUG-095 - Non-PNG images are validated by header only

Sites: `scripts/litehtml-prepare/prepare.js`.
PNG payloads are now decoded and placeholders capped, but other formats still use header dimensions, and animated PNG validation covers the default image only.
Reported by: visual-projects.
