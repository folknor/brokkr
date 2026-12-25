# Script bench runner defect hunt

Static reading only. I traced the cases below through the runner, its tests and the boundaries it calls. The examples are regression cases derived from the code. I did not execute them. The first two findings can change which measurements get accepted or attempted.

## A failed cleanup can leave a full iteration invisible to the next trim

**High.** Trimming scratch in `docs/commands/bench.md` says brokkr refuses a trim while another iteration directory remains in the container. The reason given is that its allocated blocks cannot be trimmed. Placement and cleanup in `reference/bench-resources.md` describes two names under which that directory can survive.

In `src/bench/runner/host.rs`, `retained_iterations` only recognizes names starting with `ITERATION_DIR_PREFIX` (`.brokkr-iteration-`). In `src/reservations/store.rs`, `reclaim_directory` first renames the directory to `.brokkr-private-ID`, verifies its identity, syncs the parent and then calls `private_cleanup::remove_tree`. A failure during removal can leave a populated directory under that second name. An empty staging directory left during allocation is a different case.

For example, a child leaves a large file in a scratch subdirectory and removes the owner's search permission on that subdirectory. As an ordinary user brokkr can rename the iteration and then fail to traverse the subtree. The trimmed iteration fails its release check. A later arm or cell still runs. The next lease scan retries cleanup, but a persistent failure becomes a retained reservation in `Transaction::scan`. The new iteration uses a different sibling directory, so `launch::conflict` need find no overlap. The trim scan sees only its own public name and the ignored staging name. It can run the helper and record a successful trimmed sample with the old blocks still allocated. Concurrent reclamation outside the serial flock also creates a window between rename and complete removal.

Make the lease layer supply the trim admission check with all unfinished iteration directories for that container, including ones being reclaimed. Distinguish empty abandoned allocation stages from retained data. Test a failure after rename with a populated subtree, followed by a second trimming arm, then retry after successful cleanup. The second trim must wait or refuse while the data remains.

## A real run checks the descriptor name twice and misses replacement of the configured input

**High.** Binding params in `docs/brokkr.toml.bench.md` promises refusal without caching if the input path comes to name a different file while hashing. The run must also hash the pinned object described in `reference/bench-resources.md`. Both checks matter.

In `src/bench/params.rs`, `digest_one` passes `ReadHold::digest_path` to `cached_path_digest` for a real run. That path is a procfs descriptor link. In `src/preflight/digest.rs`, `hash_file_cached` builds its final name check from that same path. Consequently `hash_file_stable` compares the open file with the held descriptor again. Nothing in that check looks up the original input name. On success the digest can enter the cache and be saved. Dry runs pass the configured name directly.

Use an eligible, stable, uncached large file A reached through a symlink. While a real run reads A, atomically replace the symlink with one to file B. This leaves A's own stamp unchanged. Even a configured pin for A passes. The runner can proceed to a build and store an attempted run. If the link still points to B, `Iteration::admit_with_inputs` detects the change later, after the build. That later check prevents a normal iteration from starting with B, but does not implement the promised digest refusal. The same distinction applies if a preflight replaces the link before hashing.

Carry the advertised name alongside the pin into the digest operation. Recheck that name against the pinned object before accepting the digest and before recording a cache miss. Exercise the symlink swap at the final inspection boundary and assert that the invocation stops before the build and that no new cache entry was published. An ordinary overwrite test can pass on the descriptor stamp check alone.

## JSON size checks happen after potentially exponential allocation

**High impact on failure.** JSON in `docs/commands/bench.md` promises that `json.encode` refuses output past 16 MiB. The reader in `src/bench/lua.rs` expands a Lua table graph into a fully owned tree before any byte check. Every reference traversed by `table_value` recursively copies its entire subtree. `json::encode` then constructs a second tree with `to_json` before it reaches the bounded writer.

A small acyclic Lua value illustrates the gap.

```lua
local t = {"x"}
for i = 1, 35 do t = {t, t} end
json.encode(t)
```

The input has 36 tables and stays within the depth limit. Expansion asks for over 34 billion copies of the leaf alone. On a developer machine the process can run out of memory long before it can return the documented size error. The VM interrupt watcher cannot stop this Rust traversal at a Lua safepoint. Record extraction and contract spec conversion share the expansion. For a remote record, `DocumentBudget::admit` runs only after the entire iteration exists.

Charge encoded bytes or a conservative lower bound during traversal, before copying each occurrence. A streaming encoder can sort the keys of the current object and visit values in that order. Preserve legal repeated references and distinguish them from cycles. Test a shared subtree with a small injected budget and verify early termination with bounded work. Apply the applicable document budget during remote record extraction without imposing the JSON string limit on ordinary records.

## An accepted iteration deadline panics after the build

**Medium.** The CLI and config use `config::bench::deadline` in `src/config_parts/bench.rs`. It accepts a finite positive value that fits a nonzero `Duration`. For example, `deadline = 1e19` fits the unsigned seconds field. On Linux it exceeds the signed seconds range of an `Instant` even before adding the current clock.

`host::run_iteration` calls `lua::Deadline::from_now` after resource admission and reset. That constructor uses `Instant::now() + limit`, which panics on overflow. An accepted option can therefore terminate the invocation with no stored outcome after a successful build. A dry run never constructs the instant. The child supervisor in `src/output/child.rs` already uses `checked_add` for this case.

Use checked arithmetic and represent a deadline beyond the clock's range as unreachable, preserving existing config acceptance. Cover both option and config parsing through deadline construction. The spinning-script and child tests in `runner/host_tests.rs` exercise ordinary limits.

## A timed-out probe can leave its lease held and still allow more probes

**Medium.** Preflight in `docs/commands/bench.md` classifies an unreleased lease as a machinery failure that ends preflights at that arm. An ordinary deadline overrun is a refusal that allows collection of other arms' errors.

In `src/bench/runner/completion.rs`, `Completion::Preflight.finish` handles `Ending::Deadline` before the common release check. It appends any release error to the text but always returns `Abort::Fail`. Through `lua::call_hook` and `runner::judge` this is a recoverable refusal. A surviving descendant holding the lease after the deadline and release window can therefore overlap the next arm's probe. A normally exited leader with the same release failure returns `Abort::Machinery` and stops the loop.

Keep both diagnostics and give a failed release machinery status even on deadline. The existing fixture tests cover a measured deadline plus release failure and a preflight deadline alone. Combine both flags on a preflight response and verify the machinery result. A two-arm driver test should verify the second probe never starts.

## Rounds stop collecting hook refusals at the first bench or commit

**Medium.** Validate and Preflight promise to name every refusing arm. Rounds explicitly runs preflight per bench and commit. The error collection boundary in `src/bench/runner/mod.rs` is a single `PreparedBench` for pure hooks and a single bench/commit pair for preflights.

For `--rounds 1 a,b` with two failing validators, `rounds::plan_invocation` collects a `Result<Vec<_>, _>` and stops when the first `prepare_bench` returns an error. With successful validators but two refusing preflights, `prepare` uses `preflight_arms(...)?` inside the loop over needed pairs. Only the first pair's refusals survive. With two commits and one bench, even that diagnostic uses only the bench and param label, so the user cannot tell which commit failed a `since()` condition. The ordinary multi-arm refusal test exercises a single pair.

Collect script refusals across the invocation for each hook phase, include the commit in multi-commit preflight labels, and retain immediate termination for interrupts and machinery errors. Test two refusing benches and two refusing commits separately.

## Help discards valid dependent keys when one parent lacks a table

**Medium.** Options in `docs/commands/bench.md` says a parent given several values lists the keys under each path. For a parent selecting `data.a` and `data.b`, let only `data.a.variants` exist. Ask for help with both parents and a dependent from `data.{parent}.variants`.

`params::values_for` accumulates successful paths, then returns a single error on the first failed walk. `runner::describe` prints only "keys unknown" and loses even the successfully collected list. Reversing the parents skips that list entirely. The existing test covers multiple successful paths and a bad parent separately.

Return one listing or diagnostic per distinct substituted path. Test both parent orders and verify that the valid list and the missing path both appear.

## Executable resolution loses the OS error before Lua can read it

**Medium.** Preflight promises `r.start_errno` when there was an OS error. For a direct missing path such as `program = "./absent"`, `process::spawn::check_executable` receives ENOENT from metadata. It collapses that and ENOTDIR to `Absent`. Other errors also become text in `lookup_executable`. `bench::external::StartError` has only operation and reason, and `PreflightHost::launch` always passes `None` to `not_started` for resolution failures. Lua sees `start_operation = "resolve"` and no errno. The existing errno tests cover failures at exec.

Keep the OS error on direct-path resolution through the Lua projection. A PATH search with several rejected candidates may have no single meaningful errno. Test that a missing direct path and a path with a non-directory intermediate component remain distinguishable.

## Smaller contract discrepancies and structural costs

- **Preflight option presence gets lost.** The documented preflight exclusions include `measured`, `cold` and `warm`. `lua::options_at` folds explicit false and empty lists into defaults. `policy::declare_preflight` consequently accepts `{program="tool", measured=false, cold={}, warm={}}` and launches it. Check option presence in the phase-aware parser or describe the exclusions as applying only to active settings.
- **Contract fixtures can silently miss a cache probe.** The strict fixture contract describes `page_cache` entries by input path. `Session::lifecycle` checks `files` against bound inputs but skips this check for `page_cache`. A misspelled path is accepted and `VirtualPreflight::page_cache` returns success for the actual path. Validate supplied cache paths against bound inputs once binding succeeds. This does not require every entry to be queried.
- **Rounds reread the shared library per bench.** `rounds::plan_invocation` calls `prepare_bench` per target, and `freeze` calls `Library::read` afresh each time. Two competitors can compile different versions of the same helper if it changes during preparation, even between the first and second validators. Each individual frozen copy is stable thereafter. The contract suite already caches libraries by path. An invocation-wide source cache would avoid this extra axis of variation and repeated compilation.
- **The schedule limit comes after expensive expansion.** `params::expand` clones partial bindings across the entire Cartesian product, including owned Lua values. Pure hooks run for those arms before `grid` checks even the one-round slot limit. `plan::intern` then linearly searches accumulated keys for each arm. A two-competitor invocation with two independent 300-key scalar fans creates 180,000 arms for a schedule that cannot fit 100,000 slots. Use the known rounds and competitor counts to bound expansion as soon as excess is provable, and index structured keys while keeping first-seen order.
- **Two descriptions disagree with the implementation.** Hotpath capture in `docs/commands/bench.md` says nothing bounds the whole run against the remote limit. Destination and `Attempt::iterate` describe and implement a failed prefix at that limit. The module comment in `src/bench/external.rs` says relative lookup uses the child's working directory. Measured calls resolve from the project root before spawning in the private work directory, as the command and resource docs specify.
