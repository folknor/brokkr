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

## BUG-132 - Wave 5 review loose ends

Sites: `src/check_cmd/accounting/reconcile.rs`, `src/lock/collector.rs`, `src/atomic_write.rs`, `src/sidecar_fmt.rs`, `scripts/litehtml-prepare/smoke.js`.
`Detail::EngineSignal` would serialize as `{"engine_signal": N}` while `as_str` says `signal` (nothing emits it yet). With no tick rate, the collector's unreadable-process count loses its time cut where it used to assume 100 Hz. `replace_symlink` does not clear a leftover temp name before `symlinkat` and never cleans up after a failure. No test now covers `Timeline::segments()` for a lone `i64::MAX` sample. The prepare smoke test uses port 65536 in cache-hit URLs, which WHATWG `URL` rejects.
Reported by: wave 5 reviewer (lateral).

## BUG-133 - Wave 6 review loose ends

Sites: `src/git/command.rs`, `src/lock/cgroup.rs`, `src/deps/ccu.rs`.
Git mutations run with no deadline, so a hung `git worktree add` or `worktree remove` (hooks, LFS) is bounded only by a signal. `select_parent` keeps only the last failure when several writable cgroup mounts fail. A release dated in the future is left out of the stale list silently rather than recorded as a gap.
Reported by: wave 6 reviewer (lateral).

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

## BUG-126 - Clean reference says env writes the hash cache, and kill doubles a failure line

Sites: `reference/clean.md`, `src/lock_cmd.rs`.
`reference/clean.md` still says a lockless `brokkr env` writes the hash cache, though `env` stopped writing it. In `stop_scoped_holder`, a failed stop adds both the error and a separate "stop target" line, so the target reads as a second failure.
Reported by: wave 5 reconciler (lateral).

## Lock, process and reservations

## BUG-041 - Sequence exhaustion refuses a new queue ticket

Sites: `src/lock/queue.rs`.
Gone waiters no longer hold a place or consume a sequence number, and removal retries after acquisition. Sequence exhaustion still refuses a new ticket, because wrapping would break FIFO order and interrupted renumbering could leave a partial order; this needs a comment at the site before the entry closes.
Reported by: lock.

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

## BUG-129 - Typed iteration reader drops indices, and old migrations build rows permissively

Sites: `src/db/query.rs`, `src/db/migrate.rs`, `src/bench/results/mod.rs`, `src/env.rs`.
The typed results reader sorts by `run_idx` and discards the indices, so a list with a gap of the expected length looks complete. The historical SQL migration has two permissive row builders of its own. The fallback for an entirely unreadable `record.hotpath` can print the whole JSON payload. The four `env` memory fields still fall back to a number when meminfo lacks them.
Reported by: wave 5 fixers (lateral).

## Worktree, deps and crit

## BUG-085 - Publication analysis skips registry-only edges to workspace members

Sites: `src/deps/publish_cycle.rs`.
Publication checks now need a declared local path to identify a member. A registry-only declaration naming a member (a future workspace release) cannot be proved to be that member from the declaration alone, so such edges stay outside the publication check; this needs a comment at the site before the entry closes.
Reported by: worktree-clean-git-deps.

## BUG-130 - Focus merges routes through same-named packages from different sources

Sites: `src/cargo/metadata.rs`, `src/deps/focus.rs`.
Focus deduplicates by rendered name and version, so distinct package-id routes collapse into one displayed chain when packages from different sources share a name and version.
Reported by: wave 5 fixer (lateral).

## BUG-131 - Maintenance follows symlinked snapshot entries, and the clean guide overstates gating

Sites: `src/maintenance.rs`, `src/clean.rs`, `docs/commands/clean.md`.
The snapshot maintenance loop opens each artifact child as a directory before checking its type, so it can traverse a symlink. The clean guide describes isolated targets and artifact snapshots as reservation-gated, while their handlers remove directly. `clean --dry-run` still writes a command-history row at startup.
Reported by: wave 5 fixers (lateral).

## Visual projects and datasets

## BUG-088 - Sluggrs first approval can read as absent before confirmation

Sites: `src/sluggrs/cmd.rs`, `src/sluggrs/db.rs`.
Publication is now recorded when `visual` reads a valid embedded approval, and later deletion reports `ERROR`. A first approved PNG that disappears before confirmation or observation still reads as absent (confirming before the rename would misclassify interrupted approvals), and old run completion stays unknown because those records lack the evidence.
Reported by: visual-projects.

## BUG-095 - Non-PNG images are validated by header only

Sites: `scripts/litehtml-prepare/prepare.js`.
PNG payloads are now decoded and placeholders capped, but other formats still use header dimensions, and animated PNG validation covers the default image only.
Reported by: visual-projects.
