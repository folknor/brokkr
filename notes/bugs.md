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

## BUG-102 - Typed reducer checks EOF only on streams with test activity

Sites: `src/test_runner/outcome.rs`.
Serial check now requires a typed `Pass`, and the reducer requires EOF on active test streams, but a cancelled stream that delivered no test records is not an active stream, so its missing EOF is not checked.
Reported by: wave 1 fixer (lateral).

## BUG-103 - Shared process snapshot can be silently partial

Sites: `src/process/table.rs`, `src/serve/carriers.rs`.
The snapshot skips individual directory-entry and stat errors, so a successful snapshot can be incomplete. The serve scanner rechecks identity after reading the environment, while the orphan reaper ties verification to signal delivery.
Reported by: wave 1 fixer (lateral).

## BUG-104 - Focus output for one package can grow exponentially

Sites: `src/cargo/metadata.rs`, `src/deps/focus.rs`.
The walk now keeps one active path and emits chains one package at a time, preserving every converging route and the output format. The complete sorted output for one package can still grow exponentially; a cap or shortest-path policy would omit routes the docs promise.
Reported by: wave 1 reviewer (lateral).

## BUG-105 - Litehtml scoring treats folded inline boxes asymmetrically

Sites: `src/litehtml/compare.rs`.
A reference-only inline element is excluded from scoring, while a pipeline-only inline element is scored as `MissingFromReference`.
Reported by: wave 1 reviewer (lateral).

## BUG-106 - Manifest walker skips inline package and target dependency tables

Sites: `src/manifest.rs`.
Inline workspace tables are now indexed, but the structural walker still skips inline package and target dependency tables.
Reported by: wave 3 fixer (lateral).

## BUG-107 - One unreadable run-log entry now skips all pruning

Sites: `src/run_log.rs`.
An incomplete directory listing now warns and skips pruning for the whole run, where the old code skipped only the bad entry. Retention is less robust to a single unreadable entry.
Reported by: wave 1 reviewer (lateral).

## BUG-108 - Results table re-reads child-ranked runs one round trip each

Sites: `src/bench/results/mod.rs` (`table`).
Child-ranked rows are reloaded with children to show child wall, which against a remote server costs one extra round trip per such row.
Reported by: wave 1 reviewer (lateral).

## BUG-006 - Journal replay cannot name a build failure

Sites: `src/test_cmd/run.rs`, `src/check_cmd/accounting/reconcile.rs`.
`BuildFailed` lanes now record `passed: false`, but replay ignores the `passed` field and has no build-specific record, so it cannot say a build failure is why those tests never ran.
Reported by: test-runner.

## BUG-117 - Linker failure pairing dropped its leading-whitespace trim

Sites: `src/cargo_filter.rs` (`linker_failure_detail`).
The could-not-compile pairing compares `starts_with` without the `trim_start()` the old code applied, so a block that keeps leading whitespace stops matching.
Reported by: wave 2 reviewer (lateral).

## BUG-110 - Test prebuild blames every capture failure on a held pipe

Sites: `src/test_cmd/plan.rs`.
The prebuild describes every aggregate capture failure as a pipe held open by a descendant, but a reader fault now triggers it too, so the diagnostic can misname the cause. The incomplete artifact list is still rejected.
Reported by: wave 2 fixer (lateral).

## BUG-007 - Build-error scan relies on stderr text when launch markers are absent

Sites: `src/test_cmd/verdict.rs`.
The scan now stops at Cargo's `Finished`, `Doc-tests` or harness launch line and needs an unsuccessful Cargo exit. With neither launch markers nor typed activity, classification still rests on stderr text.
Reported by: test-runner.

## BUG-010 - Support fingerprint omits linked-library directory contents

Sites: `src/check_cmd/test_execution.rs`.
Support artifacts are now attributed by Cargo's package id and colliding paths are refused. Link-search directory contents remain outside the fingerprint: Cargo reports directory names, and hashing them recursively would take in unrelated files while still missing libraries found through inherited search paths.
Reported by: check-orchestration.

## BUG-118 - Focused stderr forwarder can suppress doctest stderr

Sites: `src/test_cmd/display.rs`.
The forwarder switches modes on binary launch lines only, so doctest stderr can still be suppressed as compile chatter. Separately, `reference/check-internals.md` describes the shim descriptor handoff backwards: the listener sends the write end to the shim.
Reported by: wave 3 fixer (lateral).

## BUG-119 - Reconciliation labels every terminal Failed as Assertion

Sites: `src/check_cmd/accounting/reconcile.rs`.
A nextest failure caused by a signal is recorded with the right outcome but its detail says `Assertion`, losing the signal cause.
Reported by: wave 3 fixer (lateral).

## BUG-120 - Inline doctest obligations ignore forwarded package flags

Sites: `src/check_cmd/prepare.rs`.
Doctest accounting now follows forwarded selectors, but inline doctest obligations still use the planned package selection, while forwarded Cargo package flags can change which packages Cargo selects.
Reported by: wave 3 fixer (lateral).

## BUG-012 - An independent SIGKILL after shutdown still reads as Interrupted

Sites: `src/check_cmd/nextest_lane.rs`.
Only the signal nextest sends for this lane's zero-grace shutdown (SIGKILL) now maps to `Interrupted`. An independent SIGKILL reported after a shutdown request is indistinguishable, because nextest exposes the wait status without the sender.
Reported by: check-orchestration.

## Convention gates

## BUG-016 - Manifest workspace lookup depends on the scan including the owning root

Sites: `src/manifest.rs`.
Both checks now resolve a member against its own scanned workspace, but only roots the manifest selector scans are known. If a nested workspace root is left out of the scan, the outer scanned workspace becomes the nearest match and supplies the wrong aliases or versions. Version alignment also still takes the first applicable declaration per dependency key, so differing versions under one key across target or kind tables escape comparison.
Reported by: convention-gates.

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

## BUG-121 - cargo_env argument scan misses clustered and subcommand help

Sites: `src/cargo_env.rs`.
The scan now consumes global option values, but clustered short options such as `-vCdir` and built-in subcommand help such as `cargo build --help` still reach evaluation, and config-loading errors propagate before the Cargo env failure recorder.
Reported by: wave 3 fixer (lateral).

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

## BUG-113 - Spawn refusal-marker writes and lease paths are unchecked

Sites: `src/process/spawn.rs`, `src/reservations/mod.rs`.
Child-side refusal-marker writes ignore write failures, so an interrupted write can surface a refused launch as a generic spawn error. Per-lease diagnostics still show an unquoted path pattern, which splits if copied into a shell when the store path has spaces.
Reported by: wave 2 fixer (lateral).

## BUG-114 - Worktree checkout key uses a 32-bit path hash

Sites: `src/worktree.rs`.
Slots now key on full commit ids, but the checkout directory key is 32 bits of the canonical-path hash plus the directory name, so same-named checkouts can collide independently of the commit.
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

## BUG-097 - TOML decode errors can quote credential-bearing source lines

Sites: `src/config_parts/user.rs`, `src/bin/results_server/deploy.rs`.
URL validation no longer echoes the URL, but a TOML decoding error in either config loader quotes the offending source line before URL validation runs, so a malformed line holding a credentialed URL is printed.
Reported by: wave 1 fixer (lateral).

## Host and output

## BUG-098 - Run-log stamp creation saturates at u128::MAX

Sites: `src/run_log.rs`.
Pruning now compares decimal magnitude of any accepted filename, but creation still uses `u128` stamps. A larger decimal filename takes part in pruning but cannot advance the next stamp, and an occupied `u128::MAX` stamp exhausts the naming retries because each increment saturates.
Reported by: wave 1 fixer (lateral).

## BUG-099 - env labels a physical-core fallback as an L3 domain, and mount device escapes block model lookup

Sites: `src/env.rs`, `src/cpu_topology.rs`, `src/host/storage.rs`.
When L3 data is absent the budget probe falls back to all affinity-allowed physical cores, but the `l3 domain:` line can still label that count as a cache domain. Mount device fields keep their kernel escape spelling, so model lookup can fail for an escaped `/dev/` name.
Reported by: wave 1 fixer (lateral).

## BUG-065 - Bench dry run can race an input writer

Sites: `src/bench/params.rs`.
Dry run and `env` no longer write the hash cache. Dry run still takes no input hold, by documented design (a hold would write a lease and could refuse a preview), so it can race an input writer.
Reported by: bench, host-fs-output.

## Bench, stores and results

## BUG-100 - Remote Selected reply can name a UUID outside the requested prefix

Sites: `src/bench/results/mod.rs`.
The run reader now checks UUID, project and index against the selection, but a remote `Selected` reply is not itself checked against the requested prefix, so the check verifies against whatever the server selected.
Reported by: wave 1 fixer (lateral).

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

## BUG-077 - Sidecar writes narration into its JSONL stream

Sites: `src/output/console.rs`, `src/sidecar_cmd/mod.rs`, `src/main_parts/bootstrap.rs`.
Stored-capture and clock warnings use ordinary `warn`, and empty-query notices use `result_msg`, but the sidecar command doesn't reserve stdout. Typed capture warnings omit the UUID and run index.
Reported by: results-server-and-stores.

## BUG-078 - Combined results queries disagree about candidates

Sites: `src/results_cmd.rs`, `src/sidecar_cmd/mod.rs`, `src/db/query.rs`, `src/db/format/table.rs`.
`--limit` applies separately to typed and script-bench lists with different recency and no global sort. The remote store is probed even for filters that exclude script benches. The early "no results yet" branch hides a sidecar-only UUID when `results.db` is absent. Typed rows load without children, so `captured_env` is empty although there is an env column and the SQL filter matches env. The grouped branch skips the documented library-versus-CLI comparison.
Reported by: results-server-and-stores.

## BUG-081 - Marker producers disagree on the tag channel

Sites: `../ratatoskr/crates/app/src/harness/mod.rs`, `src/sidecar.rs`.
Ratatoskr reserves `@` but allows `%` at the start of a marker name, which brokkr reads as the tag channel. Cross-repo, filed as ratatoskr#5.
Reported by: results-server-and-stores.

## Worktree, deps and crit


## BUG-083 - deps --json shares stdout with operator output

Sites: `src/main_parts/bootstrap.rs`, `src/deps/render.rs`, `src/deps/focus.rs`, `src/deps/mod.rs`, `docs/commands/deps.md`.
Both renderers print NDJSON directly, but stdout isn't reserved, so lock waits, fresh-hold warnings and errors share the stream. `--no-fail` is documented as always exiting zero, yet metadata, config and render failures still error. Focus puts the display path spelling into JSON.
Reported by: worktree-clean-git-deps.

## BUG-085 - Publication analysis skips registry-only edges to workspace members

Sites: `src/deps/publish_cycle.rs`.
Publication checks now need a declared local path to identify a member. A registry-only declaration naming a member (a future workspace release) cannot be proved to be that member from the declaration alone, so such edges stay outside the publication check.
Reported by: worktree-clean-git-deps.

## Visual projects and datasets

## BUG-088 - Sluggrs legacy approvals lack a digest

Sites: `src/sluggrs/cmd.rs`, `src/visual/db.rs`.
New approvals embed the record in the PNG and publish with one rename. Legacy approval pairs have no digest until brokkr replaces the image, older runs keep unknown completion, and a first approved image that disappears before brokkr confirms publication locally reads as absent.
Reported by: visual-projects.

## BUG-089 - Litehtml publication still has a window after marker removal

Sites: `src/litehtml/reference.rs`, `src/cli/visibility.rs`.
Publish now validates both artifacts, stages beside the destinations and records digests. It keeps the three `chrome.*` paths rather than generation directories behind one atomic pointer, so a failure after marker removal can still leave the reference unusable, and the unlocked `visual-status` can briefly show `STALE` during publication. A scoring error also returns before refreshing `offenders.txt`, leaving a prior run's list (`src/litehtml/cmd.rs`).
Reported by: visual-projects, host-fs-output.


## BUG-094 - Prepare and extract alter the documents they process

Sites: `scripts/litehtml-prepare/prepare.js`.
Documented external-CSS removal handles one `@import url(...)` shape, and `cmdPrepare` doesn't remove stylesheet links. The attribute serialiser escapes only quotes. Extraction puts all sibling cell stubs before the selected cell, which reorders columns, and drops body attributes and `<colgroup>` context. Outline emits raw ids and classes as selectors and assumes ids are unique.
Reported by: visual-projects.

## BUG-095 - Chrome capture and image fetch URL handling

Sites: `src/litehtml/capture.js`, `scripts/litehtml-prepare/prepare.js`.
Capture concatenates `file://` with a raw path, so URL-significant characters change what Chrome opens, and `browser.close()` runs only on success. Redirect handling recognises `/`-relative targets by concatenation, so path-relative and scheme-relative redirects resolve wrongly. The image cache writes before the caller proves the response is an image, so an invalid 200 persists as a hit, and the hit path accepts up to 128 MiB while the network refuses over 20 MiB.
Reported by: visual-projects.

## BUG-096 - Dataset validation and inventory misfire

Sites: `src/config_parts/parser.rs`, `src/datasets/status.rs`, `src/bench/params.rs`.
`sha256` rejection walks every nested key and fires on a dataset or variant named `sha256`, and its remedy names `xxhash` where plain paths use `xxh128`. `env` runs the file-or-tree digester on `file` entries, so it can report a directory as present or verified while bench binding needs a regular file. Inventory labels can collide (a PBF variant `osc.1` and OSC sequence `1`), and a registry holding only an empty snapshot produces no row.
Reported by: visual-projects.
