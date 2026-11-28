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

## BUG-104 - Focus path enumeration can grow exponentially

Sites: `src/cargo/metadata.rs` (`normal_paths_to_members`).
Converging routes are now kept by enumerating every simple reverse path with per-path ancestry and no visited set. In a large converging graph (focusing `libc` or `cfg-if` in a big workspace) the path count can explode; the reachability prune removes only dead branches.
Reported by: wave 1 reviewer (lateral).

## BUG-105 - Litehtml scoring treats folded inline boxes asymmetrically

Sites: `src/litehtml/compare.rs`.
A reference-only inline element is excluded from scoring, while a pipeline-only inline element is scored as `MissingFromReference`.
Reported by: wave 1 reviewer (lateral).

## BUG-106 - Manifest workspace and publication edges miss inline and non-canonical spellings

Sites: `src/manifest.rs` (`WorkspaceRoots::new`), `src/deps/publish_cycle.rs`.
`WorkspaceRoots` indexes only a standard `[workspace]` table, so an inline `workspace = { ... }` root is silently skipped. Publication matches member edges by comparing `dep.path` with the member manifest parent byte for byte, so a symlinked or non-canonical path drops a real edge and can hide a cycle.
Reported by: wave 1 reviewer (lateral).

## BUG-107 - One unreadable run-log entry now skips all pruning

Sites: `src/run_log.rs`.
An incomplete directory listing now warns and skips pruning for the whole run, where the old code skipped only the bad entry. Retention is less robust to a single unreadable entry.
Reported by: wave 1 reviewer (lateral).

## BUG-108 - Results table re-reads child-ranked runs one round trip each

Sites: `src/bench/results/mod.rs` (`table`).
Child-ranked rows are reloaded with children to show child wall, which against a remote server costs one extra round trip per such row.
Reported by: wave 1 reviewer (lateral).

## BUG-002 - Libtest listing tally adds child-supplied counts unchecked

Sites: `src/check_cmd/isolate.rs`.
The text listing tally sums `u64`s from the child with unchecked addition: a panic under overflow checks, a wrap otherwise.
Reported by: check-orchestration.

## BUG-006 - Journal replay cannot name a build failure

Sites: `src/test_cmd/run.rs`, `src/check_cmd/accounting/reconcile.rs`.
`BuildFailed` lanes now record `passed: false`, but replay ignores the `passed` field and has no build-specific record, so it cannot say a build failure is why those tests never ran.
Reported by: test-runner.

## BUG-116 - Test-lint allow announcement vanishes on a refused destination

Sites: `src/check_cmd/diagnostics.rs` (`announce_test_allows`).
An `Err` from `allow_destination`, such as a refused string destination, is discarded and nothing is printed. The error should surface later in the test phase, but the announce line disappears in exactly the case a reader would want explained.
Reported by: wave 2 reviewer (lateral).

## BUG-117 - Linker failure pairing dropped its leading-whitespace trim

Sites: `src/cargo_filter.rs` (`linker_failure_detail`).
The could-not-compile pairing compares `starts_with` without the `trim_start()` the old code applied, so a block that keeps leading whitespace stops matching.
Reported by: wave 2 reviewer (lateral).

## BUG-109 - Harness shim labels a sorted in-flight list as the last test started

Sites: `src/test_runner/harness_shim.rs`.
The focused footer now calls unfinished tests suspects, but the shared shim still describes a sorted list of in-flight names as the "last test seen starting".
Reported by: wave 2 fixer (lateral).

## BUG-110 - Test prebuild blames every capture failure on a held pipe

Sites: `src/test_cmd/plan.rs`.
The prebuild describes every aggregate capture failure as a pipe held open by a descendant, but a reader fault now triggers it too, so the diagnostic can misname the cause. The incomplete artifact list is still rejected.
Reported by: wave 2 fixer (lateral).

## BUG-007 - Focused build-error scan misreads doc-only test output as a compiler error

Sites: `src/test_cmd/verdict.rs`.
The scan checks all Cargo stderr, so a doc-only test's `error:` line can be classified as a compiler error when lifecycle observation is absent.
Reported by: test-runner.

## BUG-008 - Harness shim verdict decoder accepts unknown status bytes

Sites: `src/test_runner/harness_shim.rs`.
Unknown status bytes are treated as `Accept` candidates if a descriptor is present, and socket EOF is reported through `last_os_error`.
Reported by: test-runner.

## BUG-009 - Doctest accounting and argv disagree about whether doctests run

Sites: `src/check_cmd/test_execution.rs`, `src/check_cmd/accounting/plan.rs`, `src/check_cmd/check_plan.rs`, `src/check_cmd/prepare.rs`.
The argv builder reads forwarded selectors, including `--doc`, but `lane_runs_doctests` reads only the sweep and the project boolean. A forwarded named test can make accounting predict doctests Cargo will omit, and forwarded `--doc` can cause the reverse. Carrier derivation uses ambient doctest facts while carrier preparation queries them under the lane env.
Reported by: check-orchestration.

## BUG-010 - Support fingerprint omits linked-library directory contents

Sites: `src/check_cmd/test_execution.rs`.
Support artifacts are now attributed by Cargo's package id and colliding paths are refused. Link-search directory contents remain outside the fingerprint: Cargo reports directory names, and hashing them recursively would take in unrelated files while still missing libraries found through inherited search paths.
Reported by: check-orchestration.

## BUG-111 - Nextest list builder receives the whole captured stream

Sites: `src/check_cmd/nextest_lane.rs`.
Brokkr's typed inventory decoder stops at the terminal record, but nextest's own list builder still gets the whole captured stream. Cargo's normal `--no-run` stream ends at that record.
Reported by: wave 2 fixer (lateral).

## BUG-012 - Nextest maps an independent abort after cancellation to Interrupted

Sites: `src/check_cmd/nextest_lane.rs`, `src/check_cmd/accounting/reconcile.rs`.
Any abort received after cancellation began becomes `Interrupted`, so a sibling that aborted on its own loses its true outcome. The cancellation-to-event mapping also repeats the reconciler's.
Reported by: check-orchestration.

## BUG-013 - Background script failure can overwrite the reported failed phase

Sites: `src/check_cmd/phase.rs`, `src/check_cmd/concurrency.rs`, `src/check_cmd/verdict.rs`.
A background stage failure, or a saved Cargo env failure, can replace the summary's `failed_phase` after a timeout while the primary error describes another phase. The trailer then names the wrong scope.
Reported by: convention-gates, check-orchestration.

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

## BUG-025 - cargo_env help scan stops at a global option's value

Sites: `src/cargo_env.rs`.
`needs_evaluation` stops at the first plain word, including the value of a global option that `subcommand` knows to skip. A help or version launch after `-C dir` or similar can run an evaluator. Conflict discovery still walks the original cwd under `-C`.
Reported by: cargo-integration, config-cli-startup.

## BUG-026 - cargo_env evaluator sees the environment before the caller's removals

Sites: `src/output/child.rs`, `src/process/spawn.rs`, `src/cargo_env.rs`.
The unsetting runner builds the command and runs `[cargo_env]` before applying removals. A fixture variant that unsets a variable can compute a value from it and then launch Cargo without it.
Reported by: cargo-integration.

## BUG-027 - install --path package-local [env] escapes the conflict check

Sites: `src/build_info.rs`, `src/cargo_env.rs`, `src/rustflags.rs`.
Install root discovery knows Cargo reloads config from the `install --path` package, but the `[env]` conflict check starts from the launch cwd.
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

## BUG-036 - Non-UTF-8 argv or environment panics before any refusal

Sites: `src/main_parts/bootstrap.rs`, `src/bin/fstrim_helper.rs`, `src/config_parts/parser.rs` (`captured_env_map`), lock argv collectors.
Startup collects `std::env::args()` twice, including before the version fast path, and on Unix it panics on non-UTF-8 arguments. The fstrim helper repeats this. `std::env::vars()` in env capture panics on an unrelated non-UTF-8 entry before the name filter runs.
Reported by: launch-and-install, lock, process-and-reservations, config-cli-startup, host-fs-output, bench.

## BUG-037 - Some data and notice writes stay best-effort

Sites: `src/output/console.rs`, `src/main_parts/bootstrap.rs`.
Build, passthrough, history and results output now propagate write errors, and a failed run log closes and warns once. `--version` and `install --names` still use the best-effort writer and warn without changing exit status, and operator notices such as empty-result messages stay best-effort.
Reported by: launch-and-install, results-server-and-stores, config-cli-startup, host-fs-output.

## BUG-112 - results --invocation ignores filters it is documented to reject

Sites: `src/cli/schema.rs`, `src/results_cmd.rs`.
`results --invocation` accepts and ignores explicit `--top`, `--limit` and `--hidden`, though the docs say filters conflict with that view.
Reported by: wave 2 fixer (lateral).

## Lock, process and reservations

## BUG-039 - Same-process lock re-entry races registration

Sites: `src/lock/hold_protocol.rs`, `src/lock/mod.rs`, `src/main_parts/dispatch.rs`.
`HELD` is checked early and populated after service startup, drain, authorisation and cgroup entry. A second thread can miss it, open another descriptor, and poll forever for a flock this process owns. A later re-entrant guard can take the one-shot maintenance token before dispatch does.
Reported by: lock.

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

## BUG-051 - Config provenance keeps a stale array origin after a table-array merge

Sites: `src/config_parts/compose.rs`.
An empty or ordinary array records a value origin, and a later table-array merge leaves that origin in place even after entries from several files contribute. Also: `surviving_user_entries` predicts the fold's result separately from `merge_entries`.
Reported by: config-cli-startup.

## BUG-052 - User presets are dropped more broadly than documented

Sites: `src/config_parts/compose.rs`, `src/config_parts/parser.rs`, `docs/brokkr.toml.md`.
`drop_orphaned_user_presets` drops any unreferenced user-only preset, including ones never referenced, and so bypasses the dead-preset and unknown-field checks. The docs describe an exception only for presets orphaned by shadowing. Making this fatal needs config-contract approval.
Reported by: config-cli-startup.

## BUG-053 - An inaccessible config can look absent

Sites: `src/project.rs`, `src/main_parts/bootstrap.rs`.
`find_config_dir` uses `Path::exists`, so a metadata failure such as a symlink loop sends discovery to the parent or to unconfigured mode, and `check` can run without its gates. Startup otherwise refuses to ignore a broken project config. Turning this into a refusal needs config-contract approval.
Reported by: config-cli-startup.

## BUG-055 - fmt and env take the lock under different conditions

Sites: `src/cli/visibility.rs`, `src/main_parts/bootstrap.rs`, `src/env.rs`, `src/main_parts/dispatch.rs`.
Both are `LockPolicy::None`. `env` acquires when a tree policy is active or strip recovery is needed, while `fmt` acquires only for `disable_toolchain`. A strip-only tree is filtered for `env` but not `fmt`, and `fmt` misses strip recovery. `install --names` queries Cargo but suppresses the configured tree policy, so it can fail on a missing pinned toolchain where `install` works.
Reported by: config-cli-startup, worktree-clean-git-deps.

## BUG-056 - Dry runs and refusals have effects

Sites: `src/main_parts/dispatch.rs`, `src/lock/hold_protocol.rs`, `src/run_log.rs`, `src/clean/layout.rs`.
`.brokkr/.gitignore` is created before `reads_only` is consulted. Retired clean flags are refused after lock acquisition, maintenance and live-tree activation. `clean --dry-run` still takes the hold, creates and prunes run logs, runs the fresh-hold reapers, and activates or recovers tree edits. It also bypasses the reservation gate, so it can predict removals that would be refused and miss lease reclamation.
Reported by: config-cli-startup, worktree-clean-git-deps.

## BUG-057 - serve --grace values that the reader can't parse

Sites: `src/cli/schema.rs`, `src/serve/registry.rs`, `src/serve.rs`.
`--grace` accepts any `u64` seconds. The intent writes `as_millis()` as a `u128` and the reader parses `u64`, so a large value survives parsing, build and publication, then leaves the supervisor unable to read its intent. `--ready ""` succeeds immediately.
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

## BUG-065 - env and bench dry run write the hash cache

Sites: `src/bench/params.rs`, `src/preflight/digest.rs`, `src/datasets/status.rs`, `src/env.rs`, `docs/commands/bench.md`.
Bench dry run (`PinsOnly`) calls the caching digest, so a cache miss creates `.brokkr/hash_cache`, its lock and a staging file, although help says it stores nothing. Dry run also skips the input hold. `env` calls dataset status, which can populate the cache, although it describes itself as touching nothing.
Reported by: bench, host-fs-output.

## Bench, stores and results

## BUG-100 - Remote Selected reply can name a UUID outside the requested prefix

Sites: `src/bench/results/mod.rs`.
The run reader now checks UUID, project and index against the selection, but a remote `Selected` reply is not itself checked against the requested prefix, so the check verifies against whatever the server selected.
Reported by: wave 1 fixer (lateral).

## BUG-070 - Host trace window mixes clocks

Sites: `src/bench/runner/host.rs`, `src/bench/lua.rs`, `src/bench/results/host.rs`.
The runner saves a `CLOCK_BOOTTIME` block start, and the renderer adds the Lua block's `Instant` elapsed wall to it. A suspend during the block puts the computed end too early and drops readings.
Reported by: bench.

## BUG-071 - Bench evidence status errors

Sites: `src/bench/runner/preflight.rs`, `src/bench/runner/host.rs`, `src/bench/runner/mod.rs`.
Preflight folds `output_cut` into `stderr_truncated` only, so losing the end of stdout looks like a stderr problem. Real capture checks raw bytes against the per-file cap but can retain a serialised report larger than that cap. A failed trim reap returns `DevError::Reported` whose message was never emitted.
Reported by: bench.

## BUG-115 - Typed --stalls divides by the sample span

Sites: `src/sidecar_cmd/source.rs`.
Typed `--stalls` uses the sample span as a wall denominator and subtracts signed timestamps directly.
Reported by: wave 2 fixer (lateral).

## BUG-074 - Read-only typed-store opens migrate, and an old migration deletes data

Sites: `src/invalidate_cmd.rs`, `src/db/store.rs`, `src/db/schema.rs`, `src/db/migrate.rs`.
`invalidate` preview is documented as neither migrating nor writing, but it calls `RunStore::open_read_only`, whose typed opens migrate older files and can recreate a DB that vanished between opens. The v8-to-v9 results migration drops the embedded sidecar tables without transfer, and that runs on the read path.
Reported by: results-server-and-stores, worktree-clean-git-deps.

## BUG-075 - Typed sidecar decoders invent values

Sites: `src/db/sidecar.rs`, `src/db/query.rs`, `src/db/migrate.rs`.
An unknown `ending` decodes to absence, and the legacy exit code is consulted only when the column is `NULL`, so a missing or unknown terminal state can become `Sealed`. Missing sealing fields become empty name and zero, and malformed drop counts become `u64::MAX`. KV rendering prefers integer, then real, then text, while the SQL filter and the v25 redaction prefer text first.
Reported by: results-server-and-stores.

## BUG-076 - Phase summary and comparison disagree on CPU time

Sites: `src/sidecar_fmt.rs`, `src/sidecar.rs`.
Summary clamps user and system deltas independently. Compare subtracts combined sums and can go negative, which renders as no value. Both use unchecked arithmetic, and field stats sum `i64` before converting, so extreme stored counters can panic or wrap. Timeline arithmetic is unchecked too.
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

## BUG-101 - ccu severity and the displayed upgrade target can disagree

Sites: `src/deps/ccu.rs`, `src/deps/render.rs`.
`ccu` derives severity from its selected `target`, while brokkr shows the registry `latest` in the upgrade arrow, so the severity can describe a different version from the one displayed.
Reported by: wave 1 fixer (lateral).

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
