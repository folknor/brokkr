# Defects in running and measuring benches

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

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

`notes/later.md` covers the wider bench resource caps.

## BEN-001 - A failed cleanup can leave a full iteration invisible to the next trim

Reported from: bench-run, measurement.

**High.** Trimming scratch in `docs/commands/bench.md` says brokkr refuses a trim while another iteration directory remains in the container. The reason given is that its allocated blocks cannot be trimmed. Placement and cleanup in `reference/bench-resources.md` describes two names under which that directory can survive.

In `src/bench/runner/host.rs`, `retained_iterations` only recognizes names starting with `ITERATION_DIR_PREFIX` (`.brokkr-iteration-`). In `src/reservations/store.rs`, `reclaim_directory` first renames the directory to `.brokkr-private-ID`, verifies its identity, syncs the parent and then calls `private_cleanup::remove_tree`. A failure during removal can leave a populated directory under that second name. An empty staging directory left during allocation is a different case.

For example, a child leaves a large file in a scratch subdirectory and removes the owner's search permission on that subdirectory. As an ordinary user brokkr can rename the iteration and then fail to traverse the subtree. The trimmed iteration fails its release check. A later arm or cell still runs. The next lease scan retries cleanup, but a persistent failure becomes a retained reservation in `Transaction::scan`. The new iteration uses a different sibling directory, so `launch::conflict` need find no overlap. The trim scan sees only its own public name and the ignored staging name. It can run the helper and record a successful trimmed sample with the old blocks still allocated. Concurrent reclamation outside the serial flock also creates a window between rename and complete removal.

Make the lease layer supply the trim admission check with all unfinished iteration directories for that container, including ones being reclaimed. Distinguish empty abandoned allocation stages from retained data. Test a failure after rename with a populated subtree, followed by a second trimming arm, then retry after successful cleanup. The second trim must wait or refuse while the data remains.

From measurement:

**High.** The trim sequence in `docs/commands/bench.md` refuses another iteration directory in the container because its blocks are unavailable to trim. Cleanup in `src/reservations/store.rs::reclaim_directory` moves the entire populated directory back to `.brokkr-private-ID` and syncs the parent *before* recursive deletion. A failed deletion leaves that name and the durable lease for retry.

For example, leave a large file inside a subdirectory the owner cannot traverse. The cleanup walk in `src/reservations/private_cleanup.rs` fails after the rename. A subsequent transaction retries, then retains the failed reservation. The next iteration's random sibling does not overlap it. In `src/bench/runner/host.rs`, `retained_iterations` checks only `ITERATION_DIR_PREFIX`, which is `.brokkr-iteration-`. It sees no other iteration. The reset can proceed and be recorded as completed with the earlier files still allocated. The same applies to a nested mount that continues to prevent cleanup. Failing the first trimmed iteration does not protect the next invocation.

Make the reset check understand both allocation names and the lease state behind them. Account for the documented empty staging residue from interrupted allocation so it does not permanently block trims. Test a nonempty staged tree whose reclamation still fails, a successfully reclaimed tree and an empty abandoned proposal. Check the refusal before invoking any helper.

## BEN-002 - A refused iteration can change its already hashed input

Reported from: measurement.

**High.** The run's read hold in `reference/bench-resources.md` covers all arms from before the digest through publication. The v1 directory digest includes even empty directories. The resolved view in `docs/brokkr.toml.bench.md` allows a plain directory dataset and configured scratch.

Bind a v1 dataset rooted at an existing directory D. Put scratch at D/scratch, with no bench-iterations subdirectory. Use a build that leaves D alone. In `src/bench/runner/mod.rs`, `prepare` takes the union read hold and hashes the tree. Later `open_resources` in `src/bench/runner/host.rs` checks placement and capacity and calls `create_dir_all(container)` unconditionally. Only afterwards does `Resources::open` reach `Iteration::admit_with_inputs` and the conflict check. The private write under D conflicts with the run's own read hold, so admission fails. The new directories stay in D. A previously valid pin can now fail on the next invocation. No child or concurrent writer is needed.

Move creation of missing container components under the reservation gate. Check the first missing component and what will be created below it before any mkdir, including symlink-resolved paths. Avoid claiming an already existing shared container wholesale. Test that the refusal leaves both the directory listing and v1 digest unchanged, including when a different arm supplied the read hold.

## BEN-003 - The stop decision races the leader's exit in both directions

Reported from: measurement.

**High.** `docs/commands/measure.md` says a marker written before exit still wins. `docs/commands/bench.md` says a descendant's marker after the child exited stops nothing. The outcome determines whether the iteration passes and whether a nonzero exit is hidden by `stopped_at`.

- **Missed stop.** In `src/output/child.rs::supervise_child_with_stdout`, a tick calls the observer before `child.try_wait()`. Let the observer drain an empty FIFO. The leader then writes the requested marker and exits before the wait. The successful reap breaks the loop directly. There is no exit observation on this branch, even with a pidfd. In `src/sidecar.rs`, `OpenCapture::pump` and the final drain both pass no stop spec. They can retain the marker but cannot change the ending. Even exit 0 fails the required stop.
- **False stop.** Let a leader exit nonzero without the marker. While the supervisor is descheduled, a descendant holding the borrow writes the matching process marker and exits. The pidfd exit wake still calls the observer with the stop spec. `SidecarFifo::drain` tests the name and absence of a call tag. It has no writer identity or exit cutoff. `stop_at_marker` can report a successful stop for this failed leader. The clock check runs later and cannot undo that decision.

Give all exits one decision point and preserve the first observed end. Exercise both schedules with a controlled observer and a barrier around the wait. An extra drain alone cannot establish which process wrote a line. If the exact distinction is required, the stop protocol needs a leader-specific acknowledgement or equivalent evidence. Otherwise document an observable cutoff and use it consistently for all wait paths. Keep the later evidence drains separate.

## BEN-004 - Stop-marker narration can delay the stop and corrupt the measured wall

Reported from: process-output, measurement.

**High for measurements.** The bench contract says a matching marker stops the group and the deadline bounds a live child. The child supervisor's module contract says a pidfd exit wake timestamps the exit. Both are affected by the same observer ordering.

`sidecar::supervise_sidecar` drains a match, then synchronously calls `console.sidecar_msg` before returning the marker to the supervisor. This takes the renderer, appends to the log and writes stderr. A blocked stderr pipe can park the only thread that will enforce the marker, deadline and cooperative stop. Even a temporary stall can carry a live child across the deadline. The supervisor calls `expired()` after the narration and can return Deadline for a marker already matched in time.

If the pidfd has already reported exit, `wait_for_tick` has saved a paired `RunEnd`. On `Wake::Exit` a queued marker still wins, but the marker branch discards that saved time and takes `RunEnd::now(start)` after the observer and cleanup. The elapsed wall and boot interval now include the blocked print and post-exit work. The ordinary exit branch correctly uses the saved observation.

Return the match immediately, decide and act on it before narration, and retain the exit observation independently of the reason selected for the ending. Test a delayed observer on an exit wake and a matched marker with a stalled console. The stop decision should have no dependency on renderer progress.

From measurement:

**Wall inconsistency.** On the pidfd exit path a normal exit uses the saved `exit_at`. A match on that same wake discards it and takes `RunEnd::now(start)` after draining and stop handling. The reported wall and boot interval then include time after the observed exit, contrary to the sampling section.

## BEN-005 - A real run checks the descriptor name twice and misses replacement of the configured input

Reported from: bench-run.

**High.** Binding params in `docs/brokkr.toml.bench.md` promises refusal without caching if the input path comes to name a different file while hashing. The run must also hash the pinned object described in `reference/bench-resources.md`. Both checks matter.

In `src/bench/params.rs`, `digest_one` passes `ReadHold::digest_path` to `cached_path_digest` for a real run. That path is a procfs descriptor link. In `src/preflight/digest.rs`, `hash_file_cached` builds its final name check from that same path. Consequently `hash_file_stable` compares the open file with the held descriptor again. Nothing in that check looks up the original input name. On success the digest can enter the cache and be saved. Dry runs pass the configured name directly.

Use an eligible, stable, uncached large file A reached through a symlink. While a real run reads A, atomically replace the symlink with one to file B. This leaves A's own stamp unchanged. Even a configured pin for A passes. The runner can proceed to a build and store an attempted run. If the link still points to B, `Iteration::admit_with_inputs` detects the change later, after the build. That later check prevents a normal iteration from starting with B, but does not implement the promised digest refusal. The same distinction applies if a preflight replaces the link before hashing.

Carry the advertised name alongside the pin into the digest operation. Recheck that name against the pinned object before accepting the digest and before recording a cache miss. Exercise the symlink swap at the final inspection boundary and assert that the invocation stops before the build and that no new cache entry was published. An ordinary overwrite test can pass on the descriptor stamp check alone.

## BEN-006 - JSON size checks happen after potentially exponential allocation

Reported from: bench-run.

**High impact on failure.** JSON in `docs/commands/bench.md` promises that `json.encode` refuses output past 16 MiB. The reader in `src/bench/lua.rs` expands a Lua table graph into a fully owned tree before any byte check. Every reference traversed by `table_value` recursively copies its entire subtree. `json::encode` then constructs a second tree with `to_json` before it reaches the bounded writer.

A small acyclic Lua value illustrates the gap.

```lua
local t = {"x"}
for i = 1, 35 do t = {t, t} end
json.encode(t)
```

The input has 36 tables and stays within the depth limit. Expansion asks for over 34 billion copies of the leaf alone. On a developer machine the process can run out of memory long before it can return the documented size error. The VM interrupt watcher cannot stop this Rust traversal at a Lua safepoint. Record extraction and contract spec conversion share the expansion. For a remote record, `DocumentBudget::admit` runs only after the entire iteration exists.

Charge encoded bytes or a conservative lower bound during traversal, before copying each occurrence. A streaming encoder can sort the keys of the current object and visit values in that order. Preserve legal repeated references and distinguish them from cycles. Test a shared subtree with a small injected budget and verify early termination with bounded work. Apply the applicable document budget during remote record extraction without imposing the JSON string limit on ordinary records.

## BEN-007 - An accepted iteration deadline panics after the build

Reported from: bench-run.

**Medium.** The CLI and config use `config::bench::deadline` in `src/config_parts/bench.rs`. It accepts a finite positive value that fits a nonzero `Duration`. For example, `deadline = 1e19` fits the unsigned seconds field. On Linux it exceeds the signed seconds range of an `Instant` even before adding the current clock.

`host::run_iteration` calls `lua::Deadline::from_now` after resource admission and reset. That constructor uses `Instant::now() + limit`, which panics on overflow. An accepted option can therefore terminate the invocation with no stored outcome after a successful build. A dry run never constructs the instant. The child supervisor in `src/output/child.rs` already uses `checked_add` for this case.

Use checked arithmetic and represent a deadline beyond the clock's range as unreachable, preserving existing config acceptance. Cover both option and config parsing through deadline construction. The spinning-script and child tests in `runner/host_tests.rs` exercise ordinary limits.

## BEN-008 - A timed-out probe can leave its lease held and still allow more probes

Reported from: bench-run.

**Medium.** Preflight in `docs/commands/bench.md` classifies an unreleased lease as a machinery failure that ends preflights at that arm. An ordinary deadline overrun is a refusal that allows collection of other arms' errors.

In `src/bench/runner/completion.rs`, `Completion::Preflight.finish` handles `Ending::Deadline` before the common release check. It appends any release error to the text but always returns `Abort::Fail`. Through `lua::call_hook` and `runner::judge` this is a recoverable refusal. A surviving descendant holding the lease after the deadline and release window can therefore overlap the next arm's probe. A normally exited leader with the same release failure returns `Abort::Machinery` and stops the loop.

Keep both diagnostics and give a failed release machinery status even on deadline. The existing fixture tests cover a measured deadline plus release failure and a preflight deadline alone. Combine both flags on a preflight response and verify the machinery result. A two-arm driver test should verify the second probe never starts.

## BEN-009 - Rounds stop collecting hook refusals at the first bench or commit

Reported from: bench-run.

**Medium.** Validate and Preflight promise to name every refusing arm. Rounds explicitly runs preflight per bench and commit. The error collection boundary in `src/bench/runner/mod.rs` is a single `PreparedBench` for pure hooks and a single bench/commit pair for preflights.

For `--rounds 1 a,b` with two failing validators, `rounds::plan_invocation` collects a `Result<Vec<_>, _>` and stops when the first `prepare_bench` returns an error. With successful validators but two refusing preflights, `prepare` uses `preflight_arms(...)?` inside the loop over needed pairs. Only the first pair's refusals survive. With two commits and one bench, even that diagnostic uses only the bench and param label, so the user cannot tell which commit failed a `since()` condition. The ordinary multi-arm refusal test exercises a single pair.

Collect script refusals across the invocation for each hook phase, include the commit in multi-commit preflight labels, and retain immediate termination for interrupts and machinery errors. Test two refusing benches and two refusing commits separately.

## BEN-010 - Help discards valid dependent keys when one parent lacks a table

Reported from: bench-run.

**Medium.** Options in `docs/commands/bench.md` says a parent given several values lists the keys under each path. For a parent selecting `data.a` and `data.b`, let only `data.a.variants` exist. Ask for help with both parents and a dependent from `data.{parent}.variants`.

`params::values_for` accumulates successful paths, then returns a single error on the first failed walk. `runner::describe` prints only "keys unknown" and loses even the successfully collected list. Reversing the parents skips that list entirely. The existing test covers multiple successful paths and a bad parent separately.

Return one listing or diagnostic per distinct substituted path. Test both parent orders and verify that the valid list and the missing path both appear.

## BEN-011 - Executable resolution loses the OS error before Lua can read it

Reported from: bench-run.

**Medium.** Preflight promises `r.start_errno` when there was an OS error. For a direct missing path such as `program = "./absent"`, `process::spawn::check_executable` receives ENOENT from metadata. It collapses that and ENOTDIR to `Absent`. Other errors also become text in `lookup_executable`. `bench::external::StartError` has only operation and reason, and `PreflightHost::launch` always passes `None` to `not_started` for resolution failures. Lua sees `start_operation = "resolve"` and no errno. The existing errno tests cover failures at exec.

Keep the OS error on direct-path resolution through the Lua projection. A PATH search with several rejected candidates may have no single meaningful errno. Test that a missing direct path and a path with a non-directory intermediate component remain distinguishable.

## BEN-012 - Preflight loses whether an excluded option was present

Reported from: bench-run.

**Preflight option presence gets lost.** The documented preflight exclusions include `measured`, `cold` and `warm`. `lua::options_at` folds explicit false and empty lists into defaults. `policy::declare_preflight` consequently accepts `{program="tool", measured=false, cold={}, warm={}}` and launches it. Check option presence in the phase-aware parser or describe the exclusions as applying only to active settings.

## BEN-013 - Contract fixtures can silently miss a cache probe

Reported from: bench-run.

**Contract fixtures can silently miss a cache probe.** The strict fixture contract describes `page_cache` entries by input path. `Session::lifecycle` checks `files` against bound inputs but skips this check for `page_cache`. A misspelled path is accepted and `VirtualPreflight::page_cache` returns success for the actual path. Validate supplied cache paths against bound inputs once binding succeeds. This does not require every entry to be queried.

## BEN-014 - Rounds reread the shared library per bench

Reported from: bench-run.

**Rounds reread the shared library per bench.** `rounds::plan_invocation` calls `prepare_bench` per target, and `freeze` calls `Library::read` afresh each time. Two competitors can compile different versions of the same helper if it changes during preparation, even between the first and second validators. Each individual frozen copy is stable thereafter. The contract suite already caches libraries by path. An invocation-wide source cache would avoid this extra axis of variation and repeated compilation.

## BEN-015 - The schedule limit comes after expensive expansion

Reported from: bench-run.

**The schedule limit comes after expensive expansion.** `params::expand` clones partial bindings across the entire Cartesian product, including owned Lua values. Pure hooks run for those arms before `grid` checks even the one-round slot limit. `plan::intern` then linearly searches accumulated keys for each arm. A two-competitor invocation with two independent 300-key scalar fans creates 180,000 arms for a schedule that cannot fit 100,000 slots. Use the known rounds and competitor counts to bound expansion as soon as excess is provable, and index structured keys while keeping first-seen order.

## BEN-016 - Two bench descriptions disagree with the implementation

Reported from: bench-run.

**Two descriptions disagree with the implementation.** Hotpath capture in `docs/commands/bench.md` says nothing bounds the whole run against the remote limit. Destination and `Attempt::iterate` describe and implement a failed prefix at that limit. The module comment in `src/bench/external.rs` says relative lookup uses the child's working directory. Measured calls resolve from the project root before spawning in the private work directory, as the command and resource docs specify.

## BEN-017 - Path folding loses required directories before '..'

Reported from: measurement.

**High for a surviving child.** The reservation module promises to protect inputs from cooperating removals, including across projects. In `src/reservations/paths.rs::resolve`, a parent component pops the descriptor, inode and resolved name. `lexical` pops the textual name too. A normal directory traversed and popped leaves no dependency in `via` or `links`.

Take a hold on `/data/helper/../input` with an existing empty helper directory. Both recorded spellings become `/data/input`. A mutation of `/data/helper` passes `overlaps` and can remove the directory. The original argument now fails lookup even though the input inode is unchanged and still pinned. The same case arises with a simple input symlink whose target is `helper/../input`. The link is recorded but helper is lost. A concrete window is a supervisor crash with a surviving borrow, followed by a guarded clean of helper. The child still needs to open the argument.

Record popped existing components as traversal dependencies, with the same directional removal test used for traversed links. Keep them separate from containment authority. Test the two spellings against removing helper, removing its ancestor and changing an unrelated sibling.

## BEN-018 - The spool veto forgets the pinned inode when the name changes

Reported from: measurement.

**Medium.** The spool contract in `reference/bench-resources.md` makes earlier spools read-only for declared writes. In `src/reservations/iteration.rs`, `PinnedSpool` retains both a file and path. `check_spool` checks identity on reads, but `admit_declared` passes only paths to `authorize`, which re-resolves each name.

Suppose a finished child left its stdout inode at an output name by renaming it, or by hard-linking it there and unlinking the original. The spool descriptor still pins that inode. A subsequent call declares the output for writing. The old spool spelling now resolves prospectively, the output is within the owner, and the write passes. The child can truncate the pinned spool through the declared output. No concurrent namespace change during the second admission is needed. The first child's namespace changes are outside the guarantee. The subsequent declared write is the step that should be refused.

Keep the pinned identities in the veto alongside current spellings. Test direct writes through the moved inode and a replacement at the former spool name. Preserve the special semantics of a builtin atomic replacement that does not write through an existing hard link.

## BEN-019 - Hotpath parsing can allocate tens of GiB for a small stored report

Reported from: measurement.

**High for result readers.** The report limits in `docs/commands/bench.md` are 16 MiB per report and 128 MiB per run. A captured JSON object can fit comfortably while its parsed representation exhausts memory.

In `src/hotpath.rs`, `parse_functions_section` reads one section description. `parse_function` copies that whole string into every retained row. A 1 MiB description and 20,000 entries shaped like `{"name":"f","calls":1}` occupy under 2 MiB in compact JSON but require about 19.5 GiB just for those copies. Each row is accepted. `src/bench/results/single.rs` and `compare.rs` parse before rendering. A small top count and the cell display limit in `src/hotpath_fmt.rs` do nothing to bound this cost.

Own the description once per section. The table and diff already take it from the first row only. Keep the row data separate from section metadata and test that adding rows cannot multiply the description's storage. This is an allocation defect in the reader, independent of the serialized budget.

## BEN-020 - Exact microsecond range endpoints can select the wrong samples

Reported from: measurement.

**Medium.** The documented range includes the start and excludes the end at microsecond resolution. `src/sidecar_fmt/filters.rs::TimeRange` parses decimal seconds as f64, multiplies by a million, then truncates. For `1.000001` the product is `1000000.9999999999`. The bound becomes 1000000. Thus `--range 1.000001..2` includes the sample at exactly one second, and `--range 0..1.000001` excludes it. This affects both samples and statistics. Neither input asks for sub-microsecond precision.

Convert the decimal significand and exponent to checked microseconds before truncation. Preserve the existing treatment of finer fractions. Test both ends, negative values and the signed limits, where f64 also merges distinct endpoints.

## BEN-021 - Raw JSONL loses timestamp information and two selectors reject t

Reported from: measurement.

**Medium.** The raw views and clock sections in `docs/commands/measure.md` promise the records as stamped. `sidecar_sample_json_projected` and `sidecar_marker_json` in `src/sidecar_fmt.rs` format seconds with three decimal places. Markers at 100 and 400 microseconds both print as 0.000. Their phase can correctly show a 300 microsecond duration while the raw events cannot reconstruct it. A sample just before a phase boundary can print on the other side. Counter JSON uses a different conversion.

The sample field table also says `t` works with `--fields`, `--where` and `--stat`. `src/request.rs` exempts it only from projection validation. The other two go through `sample_field`, and `define_sample!` in `src/sidecar.rs` omits the timestamp from both the registry and accessor. Both `--where 't>1'` and `--stat t` fail as unknown fields.

Expose exact integer microseconds in raw records or format seconds directly from integer parts. Make the field registry describe time and its units explicitly so a seconds predicate cannot accidentally compare raw microseconds. Test all three selectors and a sub-millisecond pair.

## BEN-022 - VmHWM is not carried monotonically

Reported from: measurement.

**Medium.** The sample field contract explicitly promises monotonic `hwm`. In `src/sidecar.rs`, `parse_proc_status` starts at zero and `read_proc_metrics` copies the current value. The supervisor pushes it unchanged. Both directions of `src/bench/evidence.rs` copy it verbatim. A successful status read without VmHWM after a reading of 8192 yields 0. A child switching process images can also supply a smaller reading. The peak over the whole run can still be correct while `--samples`, filters and statistics see the regression.

Carry the observed maximum per child when accepting a sample. Test 8192, missing, 1024, 9000 and reset the state for the next child. Clarify how a missing field interacts with the generic zero fallback.

## BEN-023 - Host phase windows include both endpoints

Reported from: measurement.

**Host phase boundaries.** `compute_phase_summary`, `TimelineFilters::indices` and counter filtering use half-open phases. `HostProjection::window` passes the same endpoints to `src/bench/host_trace.rs::window`, which includes both. With markers at 10, 20 and 20 microseconds a host reading at 20 contributes to the first, zero-length and final phases. This can give a phase a peak from its successor. Use a phase-specific half-open projection or explicitly distinguish shared boundary readings for deltas from gauges inside a phase. The inclusive helper itself documents its choice.

## BEN-024 - Percentile interpolation rounds a tie down

Reported from: measurement.

**Percentile rounding.** `src/sidecar.rs::linear_percentile` rounds the interpolated result. For sorted values [0, 0, 0, 10], p95 is 8.5, which rounds to 9. The computed fractional position times 10 is 8.499999999999996 and rounds to 8. Use integer hundredths and i128 weighted sums with explicit tie handling. The comment and `reference/measure-harness.md` also say bench and sidecar share this function, but the only production callers found are the two lines of the sidecar stat view.

## BEN-025 - Stall maxima start from zero

Reported from: measurement.

**Stall maxima.** `stall_totals_ns` seeds each maximum with zero. Signed counter records are accepted by the FIFO codec. A stream with `@io_wait_ns=-9` then `@io_wait_ns=-2` reports 0, a value never observed. Negative waits are questionable data, but the view promises the observed maximum. Initialize from the first observation or diagnose invalid waits explicitly.

## BEN-026 - A successful all-iteration query skips the promised child provenance

Reported from: measurement.

**Low.** Under Selecting a child, `docs/commands/measure.md` describes a stderr header with argv, PID, launch offset, wall and abnormal ending. `BenchRun::print_header` in `src/sidecar_cmd/bench.rs` returns after the count and common child index for a multi-iteration `--run all`. `warn_capture` only handles capture damage and clocks. An iteration with a signalled child and intact capture can therefore contribute raw data with no indication of its ending. Comparisons call only `warn_capture` too. Emit a compact labelled line per selected child, or document those views' narrower headers.

## BEN-027 - Phase views repeatedly scan full histories

Reported from: measurement.

**Phase views repeatedly scan full histories.** At the declared caps, 10,000 phases times 100,000 samples means a billion timestamp checks per side in `compute_phase_summary`. Host windows can add another billion. Comparison repeats the work on both sides. `Timeline::durations` also searches the remaining suffix for each unmatched start. Build one chronological projection per stream, walk the sample and host arrays once per child, and pair starts with FIFO queues per base name. Preserve arrival order for equal timestamps and raw output. `Source::calls` always returns an empty vector, so the closed library-call branches currently add complexity without serving a stored script-bench child.

## BEN-028 - Lease cleanup holds descriptors proportional to depth and backlog

Reported from: measurement.

**Cleanup consumes descriptors proportional to depth and backlog.** `private_cleanup::Directory` holds both an O_PATH descriptor and an open ReadDir for every ancestor. A deep tree can reach EMFILE on every retry before any leaf is removed. Separately, `Store::classify` retains a flock descriptor for every free durable record. If a backlog of free owners alone fills the descriptor table, later opens become possibly held unknowns. `owner_kept` then keeps every free owner and the next scan can repeat without progress. Test under a small descriptor budget. Separate inventory from bounded reclamation claims with revalidation under the serial flock, and bound the open traversal stack while preserving mount and identity checks.

## BEN-029 - Health can discard per-path capacity readings

Reported from: measurement.

**Health can discard per-path capacity readings.** `src/host/storage.rs` deliberately keeps quota effects from each fstatvfs. `src/health.rs::probe` groups by mount ID and retains only the first Space. If two store roots on one mount report different available space, their order decides whether pressure is reported for both. Preserve per-store readings through evaluation and group only compatible findings for display.

## BEN-030 - Lease records cannot represent non-UTF-8 paths the FIFO supports

Reported from: measurement.

**Native FIFO paths meet a narrower lease format.** The FIFO creation and environment code support filesystem bytes as described in the harness reference. However, `Resource` in `src/reservations/store.rs` derives JSON serialization for PathBuf fields. A UTF-8 scratch alias resolving to a non-UTF-8 directory fails record serialization before FIFO creation. The same applies to a mutation claim on a non-UTF-8 entry. Distinguish the transport guarantee from end-to-end path support. A lossless native path representation would need to keep reading the existing records.
