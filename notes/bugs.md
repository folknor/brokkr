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

Sites: `src/process/table.rs`, `src/serve/carriers.rs`.
The snapshot now records failures and serve returns `Unknown` rather than retiring on that evidence. Other snapshot consumers stay best-effort, and process churn or carriers outside serve's visibility contract can still escape a scan.
Reported by: wave 1 fixer (lateral).

## BUG-104 - Focus output for one package can grow exponentially

Sites: `src/cargo/metadata.rs`, `src/deps/focus.rs`.
The walk now keeps one active path and emits chains one package at a time, preserving every converging route and the output format. The complete sorted output for one package can still grow exponentially; a cap or shortest-path policy would omit routes the docs promise.
Reported by: wave 1 reviewer (lateral).

## BUG-006 - Journal replay cannot name a build failure

Sites: `src/test_cmd/run.rs`, `src/check_cmd/accounting/reconcile.rs`.
`BuildFailed` lanes now record `passed: false`, but replay ignores the `passed` field and has no build-specific record, so it cannot say a build failure is why those tests never ran.
Reported by: test-runner.


## BUG-007 - Build-error scan relies on stderr text when launch markers are absent

Sites: `src/test_cmd/verdict.rs`.
The scan now stops at Cargo's `Finished`, `Doc-tests` or harness launch line and needs an unsuccessful Cargo exit. With neither launch markers nor typed activity, classification still rests on stderr text.
Reported by: test-runner.

## BUG-010 - Support fingerprint omits linked-library directory contents

Sites: `src/check_cmd/test_execution.rs`.
Support artifacts are now attributed by Cargo's package id and colliding paths are refused. Link-search directory contents remain outside the fingerprint: Cargo reports directory names, and hashing them recursively would take in unrelated files while still missing libraries found through inherited search paths.
Reported by: check-orchestration.

## BUG-119 - Nextest journal drops the signal cause of a failure

Sites: `src/check_cmd/nextest_lane.rs`, `src/check_cmd/accounting/reconcile.rs`.
The misleading `Assertion` detail is gone, but nextest's live finish event carries the signal while the producer journals a generic `Failed`, so replay cannot name it. Keeping it needs a per-test cause in the producer and journal format.
Reported by: wave 3 fixer (lateral).

## BUG-012 - An independent SIGKILL after shutdown still reads as Interrupted

Sites: `src/check_cmd/nextest_lane.rs`.
Only the signal nextest sends for this lane's zero-grace shutdown (SIGKILL) now maps to `Interrupted`. An independent SIGKILL reported after a shutdown request is indistinguishable, because nextest exposes the wait status without the sender.
Reported by: check-orchestration.

## Convention gates

## BUG-016 - Adapter groups stay scoped to scanned workspace roots

Sites: `src/manifest.rs`.
Inheritance now reads omitted nested roots and version alignment compares all declarations, but adapter groups are still resolved only from scanned roots and single-key groups stay dormant, to keep existing configs behaving as before.
Reported by: convention-gates.

## BUG-122 - Several config and reply paths still trust or echo raw input

Sites: `src/config_parts/compose.rs`, `src/bench/results/mod.rs`, `src/sidecar_cmd/mod.rs`, `docs/commands/results.md`.
Project and include TOML loaders still render raw decoder errors, which can quote source lines. Remote `Elsewhere` replies trust the returned UUID and project. The sidecar no-store shortcut can return before validating a blank UUID, so the documented empty-prefix refusal depends on store availability. The results guide still says each row takes one request, and promises a canonical plan/context comparison that no reader of `library_documents` provides.
Reported by: wave 4 fixers (lateral).

## BUG-123 - Smaller recognisers and classifiers miss shapes

Sites: `src/run_log.rs`, `src/check_cmd/test_execution.rs`, `src/config_parts/check.rs`, `src/cpu_topology.rs`, `src/test_runner/procgroup.rs`, `src/check_cmd/selection.rs`, `src/cargo_env.rs`.
A directory with a valid log name takes a run-log retention slot, since recognition checks only the filename. The support-build parser skips malformed artifact records, so a drained stream can yield an incomplete inventory. The test plan prints `cache domain` as the default policy name during fallback, and the topology probe assumes `cache/index3` is L3 without reading `level`. The stderr drain emits no typed stream-end record, so losing stderr alone escapes the completeness check. The forwarded-argument classifier misses Cargo's `--all` alias for `--workspace`. The config-conflict scan can mistake a forwarded `--config` after a `cargo run` positional for a Cargo option.
Reported by: wave 4 fixers (lateral).

## BUG-124 - Orphan reaper and lock argv renderer

Sites: `src/test_orphans.rs`, `src/lock/hold_protocol.rs`.
The orphan reaper still consumes partial process snapshots, with identity verified only at signal delivery. The lock's argv renderer leaves shell metacharacters active in text it labels shell-quoted.
Reported by: wave 4 fixer (lateral).

## BUG-017 - Script check still passes two crash shapes

Sites: `src/script_check.rs`, `src/config_parts/parser.rs`.
Signal death and incomplete capture now fail the entry. A whitespace-only `expect` still matches empty output in `exact` mode, and a child crash that `sh` reports as an ordinary numeric exit still passes on the sentinel. Rejecting either changes the existing matching or exit-code contract, which needs approval.
Reported by: convention-gates.

## BUG-020 - One fixture warning naming two paths can satisfy both

Sites: `src/check_cmd/fixture_lint/manifest.rs`.
Repeated identical expectations now need distinct warnings, but a single warning whose message names two distinct paths can still satisfy an expectation for each path.
Reported by: wave 2 fixer (lateral).

## BUG-021 - Fixture lock rollback restores bytes only

Sites: `src/check_cmd/fixture_lint/lock.rs`.
Lock reads are now required before and after, and a failed seed restores the previous bytes or removes a new lock. The snapshot cannot reconstruct a symlink entry if Cargo replaces it, and a successful seed stays on disk if a later validation step fails.
Reported by: convention-gates.

## Cargo integration and launch

## BUG-023 - Injected lint allows can still lose to a later -D on fallback

Sites: `src/rustflags.rs`.
Test lint allows now go to the final matching cfg key when every target provably shares it. Unknown selectors, differing final keys and string-valued final keys keep the `cfg(all())` fallback, where a later `-D` can still win. Bench placement keeps its existing keys because the result-store validator accepts only those. Separately, Cargo skips cfg-table `rustdocflags` while brokkr models them as active.
Reported by: cargo-integration.

## BUG-024 - A message ending in a bare bracketed identifier is still ambiguous

Sites: `src/cargo_filter.rs`.
The text parser now recognises only a trailing, space-delimited lint-shaped suffix, but a message that genuinely ends in `[identifier]` is indistinguishable from a lint code.
Reported by: cargo-integration.


## BUG-030 - Guard config edit can race between compare and rename

Sites: `src/guard.rs`.
Install and remove now compare the original file contents before replacing and refuse a detected change, but a writer can still land between that comparison and the rename.
Reported by: lock.

## BUG-032 - Cache publication assumes no concurrent path swap

Sites: `src/runnables.rs`, `src/launch/helper.rs`.
Snapshots and the launch helper now verify digest and mode before reuse, replace symlink entries and stage exclusively. The checks assume nobody swaps cache paths during publication or launch. Interrupted helper writes can leave staging files in the launch cache that store maintenance does not recognise.
Reported by: launch-and-install.

## BUG-034 - Git's quiet exit on an unresolvable HEAD yields an unstamped install

Sites: `build.rs`, `src/build_info.rs`.
A failed build-time status now warns and marks the commit `-unknown`, and install stamping reports probe failures. Git's quiet exit when HEAD cannot resolve to a commit still yields an unstamped install, including for an invalid HEAD.
Reported by: launch-and-install.

## BUG-037 - Some data and notice writes stay best-effort

Sites: `src/output/console.rs`, `src/main_parts/bootstrap.rs`.
Build, passthrough, history and results output now propagate write errors, and a failed run log closes and warns once. `--version` and `install --names` still use the best-effort writer and warn without changing exit status, and operator notices such as empty-result messages stay best-effort.
Reported by: launch-and-install, results-server-and-stores, config-cli-startup, host-fs-output.

## BUG-112 - results --invocation ignores filters it is documented to reject

Sites: `src/cli/schema.rs`, `src/results_cmd.rs`.
`results --invocation` accepts and ignores explicit `--top`, `--limit` and `--hidden`, though the docs say filters conflict with that view.
Reported by: wave 2 fixer (lateral).

## Lock, process and reservations

## BUG-041 - Queue ticket sequence overflow and cleanup failures

Sites: `src/lock/queue.rs`.
Exhaustion is now refused and cleanup after acquisition is best-effort. A ticket that could not be removed keeps its place, and a later scan can still fail when it cannot remove a gone waiter's ticket.
Reported by: lock.

## BUG-114 - An existing legacy checkout-key collision stays ambiguous

Sites: `src/worktree.rs`.
New slots use a 128-bit checkout key and reuse, retention, preview and purge check both keys. An existing collision between two same-named checkouts under the old 32-bit key stays ambiguous where Git metadata cannot tell the originating checkouts apart.
Reported by: wave 2 fixer (lateral).

## Config and CLI

## BUG-052 - User presets are dropped more broadly than documented

Sites: `src/config_parts/compose.rs`, `src/config_parts/parser.rs`, `docs/brokkr.toml.md`.
`drop_orphaned_user_presets` drops any unreferenced user-only preset, including ones never referenced, and so bypasses the dead-preset and unknown-field checks. The docs describe an exception only for presets orphaned by shadowing. Making this fatal needs config-contract approval.
Reported by: config-cli-startup.

## BUG-055 - fmt and env take the lock under different conditions

Sites: `src/cli/visibility.rs`, `src/main_parts/bootstrap.rs`, `src/env.rs`, `src/main_parts/dispatch.rs`.
Both are `LockPolicy::None`. `env` acquires when a tree policy is active or strip recovery is needed, while `fmt` acquires only for `disable_toolchain`. A strip-only tree is filtered for `env` but not `fmt`, and `fmt` misses strip recovery. `install --names` queries Cargo but suppresses the configured tree policy, so it can fail on a missing pinned toolchain where `install` works.
Reported by: config-cli-startup, worktree-clean-git-deps.

## BUG-056 - clean --dry-run omits reservation and leftover predictions

Sites: `src/clean.rs`, `src/maintenance.rs`.
The preview no longer takes the hold or touches tree state, but it leaves reservation and backup checks to the real clean (the gate can reclaim leases even on a no-op), omits maintenance leftovers (identifying them safely needs a fresh hold), and still invokes Cargo metadata to resolve the target directory. Since the preview now takes no lock, that metadata read lacks the toolchain-pin window, so it can fail in a tree pinning an uninstalled toolchain where a real clean succeeds.
Reported by: config-cli-startup, worktree-clean-git-deps.

## Host and output

## BUG-065 - Bench dry run can race an input writer

Sites: `src/bench/params.rs`.
Dry run and `env` no longer write the hash cache. Dry run still takes no input hold, by documented design (a hold would write a lease and could refuse a preview), so it can race an input writer.
Reported by: bench, host-fs-output.

## Bench, stores and results


## BUG-070 - Host trace window end includes record extraction

Sites: `src/bench/runner/host.rs`, `src/bench/results/host.rs`.
The window now uses boot-clock readings at both ends, but the upper bound includes record extraction and sampler shutdown. The exact Lua return time would need a new field in the versioned run document.
Reported by: bench.

## BUG-071 - Preflight cannot attribute a drain cut to one stream

Sites: `src/bench/runner/preflight.rs`, `src/output/child.rs`.
Report caps and the trim-reap diagnostic are fixed, but on a supervisor drain cut preflight marks both previews possibly incomplete, because the per-stream drain status is private to the supervisor.
Reported by: bench.


## BUG-074 - Forced invalidation refuses an old results file with embedded sidecar rows

Sites: `src/invalidate_cmd.rs`, `src/db/migrate.rs`.
Typed reads and previews now upgrade older schemas in memory and no longer migrate or recreate files. Forced invalidation of a results file old enough to hold embedded sidecar tables refuses before migrating, since the v8-to-v9 step would drop those rows; there is no transfer. The visual stores and command history still use the shared on-disk migrating opener (`src/visual/db.rs`, `src/history.rs`).
Reported by: results-server-and-stores, worktree-clean-git-deps.

## BUG-076 - A sample at i64::MAX falls outside the final phase

Sites: `src/sidecar_fmt.rs`.
Summary and comparison now share clamped deltas and bounded arithmetic, but a sample stamped at `i64::MAX` is excluded from the final half-open phase because its exclusive end cannot be represented. The typed summary also still exposes its sample span under the legacy `wall_ms` key, and the results reader drops iteration indices, so a malformed iteration list of the expected length is not detected (`src/db/query.rs`).
Reported by: results-server-and-stores.

## BUG-077 - Sidecar --run all reports capture loss session-wide

Sites: `src/sidecar_cmd/mod.rs`, `src/db/sidecar.rs`.
Sidecar now reserves stdout and names the UUID and run in capture warnings, but with `--run all` the database API reports capture loss as one session flag, so the warning cannot name the affected runs.
Reported by: results-server-and-stores.

## BUG-078 - Typed result rows show an empty env

Sites: `src/db/query.rs`.
Typed rows still load without children, so `captured_env` is empty although the SQL filter matches env. `--limit` stays per store by choice, since typed insertion order and bench start time measure different events.
Reported by: results-server-and-stores.

## BUG-081 - Marker producers disagree on the tag channel

Sites: `../ratatoskr/crates/app/src/harness/mod.rs`, `src/sidecar.rs`.
Ratatoskr reserves `@` but allows `%` at the start of a marker name, which brokkr reads as the tag channel. Cross-repo, filed as ratatoskr#5.
Reported by: results-server-and-stores.

## Worktree, deps and crit


## BUG-085 - Publication analysis skips registry-only edges to workspace members

Sites: `src/deps/publish_cycle.rs`.
Publication checks now need a declared local path to identify a member. A registry-only declaration naming a member (a future workspace release) cannot be proved to be that member from the declaration alone, so such edges stay outside the publication check.
Reported by: worktree-clean-git-deps.

## Visual projects and datasets

## BUG-088 - Sluggrs legacy approvals lack a digest

Sites: `src/sluggrs/cmd.rs`, `src/visual/db.rs`.
New approvals embed the record in the PNG and publish with one rename. Legacy approval pairs have no digest until brokkr replaces the image, older runs keep unknown completion, and a first approved image that disappears before brokkr confirms publication locally reads as absent.
Reported by: visual-projects.


## BUG-095 - Image validation reads only the header

Sites: `scripts/litehtml-prepare/prepare.js`.
Capture URLs, redirects, browser close and the shared 20 MiB limit are fixed, but a truncated image still passes if `image-size` reads usable dimensions from its header. Placeholder allocation follows pixel dimensions rather than the byte cap, a killed cache write can leave a `.part` file until cleanup, and the pretty-printer reindents raw script and style text.
Reported by: visual-projects.
