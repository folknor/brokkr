# Measurement defect hunt

Static reading only. I traced the reservation gate, runner, supervisor, FIFO codec, store conversions, query paths, hotpath reports and host probes. I did not run brokkr, cargo or a measured child, inspect live lease state or change code. The examples below are regression cases derived from the source.

The first three findings affect what a run can claim about its inputs, reset and ending. They can occur with cooperative processes and ordinary files. I would address them first.

## 1. A refused iteration can change its already hashed input

**High.** The run's read hold in `reference/bench-resources.md` covers all arms from before the digest through publication. The v1 directory digest includes even empty directories. The resolved view in `docs/brokkr.toml.bench.md` allows a plain directory dataset and configured scratch.

Bind a v1 dataset rooted at an existing directory D. Put scratch at D/scratch, with no bench-iterations subdirectory. Use a build that leaves D alone. In `src/bench/runner/mod.rs`, `prepare` takes the union read hold and hashes the tree. Later `open_resources` in `src/bench/runner/host.rs` checks placement and capacity and calls `create_dir_all(container)` unconditionally. Only afterwards does `Resources::open` reach `Iteration::admit_with_inputs` and the conflict check. The private write under D conflicts with the run's own read hold, so admission fails. The new directories stay in D. A previously valid pin can now fail on the next invocation. No child or concurrent writer is needed.

Move creation of missing container components under the reservation gate. Check the first missing component and what will be created below it before any mkdir, including symlink-resolved paths. Avoid claiming an already existing shared container wholesale. Test that the refusal leaves both the directory listing and v1 digest unchanged, including when a different arm supplied the read hold.

## 2. A failed cleanup can silently defeat the next managed trim

**High.** The trim sequence in `docs/commands/bench.md` refuses another iteration directory in the container because its blocks are unavailable to trim. Cleanup in `src/reservations/store.rs::reclaim_directory` moves the entire populated directory back to `.brokkr-private-ID` and syncs the parent *before* recursive deletion. A failed deletion leaves that name and the durable lease for retry.

For example, leave a large file inside a subdirectory the owner cannot traverse. The cleanup walk in `src/reservations/private_cleanup.rs` fails after the rename. A subsequent transaction retries, then retains the failed reservation. The next iteration's random sibling does not overlap it. In `src/bench/runner/host.rs`, `retained_iterations` checks only `ITERATION_DIR_PREFIX`, which is `.brokkr-iteration-`. It sees no other iteration. The reset can proceed and be recorded as completed with the earlier files still allocated. The same applies to a nested mount that continues to prevent cleanup. Failing the first trimmed iteration does not protect the next invocation.

Make the reset check understand both allocation names and the lease state behind them. Account for the documented empty staging residue from interrupted allocation so it does not permanently block trims. Test a nonempty staged tree whose reclamation still fails, a successfully reclaimed tree and an empty abandoned proposal. Check the refusal before invoking any helper.

## 3. The stop decision races the leader's exit in both directions

**High.** `docs/commands/measure.md` says a marker written before exit still wins. `docs/commands/bench.md` says a descendant's marker after the child exited stops nothing. The outcome determines whether the iteration passes and whether a nonzero exit is hidden by `stopped_at`.

- **Missed stop.** In `src/output/child.rs::supervise_child_with_stdout`, a tick calls the observer before `child.try_wait()`. Let the observer drain an empty FIFO. The leader then writes the requested marker and exits before the wait. The successful reap breaks the loop directly. There is no exit observation on this branch, even with a pidfd. In `src/sidecar.rs`, `OpenCapture::pump` and the final drain both pass no stop spec. They can retain the marker but cannot change the ending. Even exit 0 fails the required stop.
- **False stop.** Let a leader exit nonzero without the marker. While the supervisor is descheduled, a descendant holding the borrow writes the matching process marker and exits. The pidfd exit wake still calls the observer with the stop spec. `SidecarFifo::drain` tests the name and absence of a call tag. It has no writer identity or exit cutoff. `stop_at_marker` can report a successful stop for this failed leader. The clock check runs later and cannot undo that decision.
- **Wall inconsistency.** On the pidfd exit path a normal exit uses the saved `exit_at`. A match on that same wake discards it and takes `RunEnd::now(start)` after draining and stop handling. The reported wall and boot interval then include time after the observed exit, contrary to the sampling section.

Give all exits one decision point and preserve the first observed end. Exercise both schedules with a controlled observer and a barrier around the wait. An extra drain alone cannot establish which process wrote a line. If the exact distinction is required, the stop protocol needs a leader-specific acknowledgement or equivalent evidence. Otherwise document an observable cutoff and use it consistently for all wait paths. Keep the later evidence drains separate.

## 4. Path folding loses required directories before '..'

**High for a surviving child.** The reservation module promises to protect inputs from cooperating removals, including across projects. In `src/reservations/paths.rs::resolve`, a parent component pops the descriptor, inode and resolved name. `lexical` pops the textual name too. A normal directory traversed and popped leaves no dependency in `via` or `links`.

Take a hold on `/data/helper/../input` with an existing empty helper directory. Both recorded spellings become `/data/input`. A mutation of `/data/helper` passes `overlaps` and can remove the directory. The original argument now fails lookup even though the input inode is unchanged and still pinned. The same case arises with a simple input symlink whose target is `helper/../input`. The link is recorded but helper is lost. A concrete window is a supervisor crash with a surviving borrow, followed by a guarded clean of helper. The child still needs to open the argument.

Record popped existing components as traversal dependencies, with the same directional removal test used for traversed links. Keep them separate from containment authority. Test the two spellings against removing helper, removing its ancestor and changing an unrelated sibling.

## 5. The spool veto forgets the pinned inode when the name changes

**Medium.** The spool contract in `reference/bench-resources.md` makes earlier spools read-only for declared writes. In `src/reservations/iteration.rs`, `PinnedSpool` retains both a file and path. `check_spool` checks identity on reads, but `admit_declared` passes only paths to `authorize`, which re-resolves each name.

Suppose a finished child left its stdout inode at an output name by renaming it, or by hard-linking it there and unlinking the original. The spool descriptor still pins that inode. A subsequent call declares the output for writing. The old spool spelling now resolves prospectively, the output is within the owner, and the write passes. The child can truncate the pinned spool through the declared output. No concurrent namespace change during the second admission is needed. The first child's namespace changes are outside the guarantee. The subsequent declared write is the step that should be refused.

Keep the pinned identities in the veto alongside current spellings. Test direct writes through the moved inode and a replacement at the former spool name. Preserve the special semantics of a builtin atomic replacement that does not write through an existing hard link.

## 6. Hotpath parsing can allocate tens of GiB for a small stored report

**High for result readers.** The report limits in `docs/commands/bench.md` are 16 MiB per report and 128 MiB per run. A captured JSON object can fit comfortably while its parsed representation exhausts memory.

In `src/hotpath.rs`, `parse_functions_section` reads one section description. `parse_function` copies that whole string into every retained row. A 1 MiB description and 20,000 entries shaped like `{"name":"f","calls":1}` occupy under 2 MiB in compact JSON but require about 19.5 GiB just for those copies. Each row is accepted. `src/bench/results/single.rs` and `compare.rs` parse before rendering. A small top count and the cell display limit in `src/hotpath_fmt.rs` do nothing to bound this cost.

Own the description once per section. The table and diff already take it from the first row only. Keep the row data separate from section metadata and test that adding rows cannot multiply the description's storage. This is an allocation defect in the reader, independent of the serialized budget.

## 7. Exact microsecond range endpoints can select the wrong samples

**Medium.** The documented range includes the start and excludes the end at microsecond resolution. `src/sidecar_fmt/filters.rs::TimeRange` parses decimal seconds as f64, multiplies by a million, then truncates. For `1.000001` the product is `1000000.9999999999`. The bound becomes 1000000. Thus `--range 1.000001..2` includes the sample at exactly one second, and `--range 0..1.000001` excludes it. This affects both samples and statistics. Neither input asks for sub-microsecond precision.

Convert the decimal significand and exponent to checked microseconds before truncation. Preserve the existing treatment of finer fractions. Test both ends, negative values and the signed limits, where f64 also merges distinct endpoints.

## 8. Raw JSONL loses timestamp information and two selectors reject t

**Medium.** The raw views and clock sections in `docs/commands/measure.md` promise the records as stamped. `sidecar_sample_json_projected` and `sidecar_marker_json` in `src/sidecar_fmt.rs` format seconds with three decimal places. Markers at 100 and 400 microseconds both print as 0.000. Their phase can correctly show a 300 microsecond duration while the raw events cannot reconstruct it. A sample just before a phase boundary can print on the other side. Counter JSON uses a different conversion.

The sample field table also says `t` works with `--fields`, `--where` and `--stat`. `src/request.rs` exempts it only from projection validation. The other two go through `sample_field`, and `define_sample!` in `src/sidecar.rs` omits the timestamp from both the registry and accessor. Both `--where 't>1'` and `--stat t` fail as unknown fields.

Expose exact integer microseconds in raw records or format seconds directly from integer parts. Make the field registry describe time and its units explicitly so a seconds predicate cannot accidentally compare raw microseconds. Test all three selectors and a sub-millisecond pair.

## 9. VmHWM is not carried monotonically

**Medium.** The sample field contract explicitly promises monotonic `hwm`. In `src/sidecar.rs`, `parse_proc_status` starts at zero and `read_proc_metrics` copies the current value. The supervisor pushes it unchanged. Both directions of `src/bench/evidence.rs` copy it verbatim. A successful status read without VmHWM after a reading of 8192 yields 0. A child switching process images can also supply a smaller reading. The peak over the whole run can still be correct while `--samples`, filters and statistics see the regression.

Carry the observed maximum per child when accepting a sample. Test 8192, missing, 1024, 9000 and reset the state for the next child. Clarify how a missing field interacts with the generic zero fallback.

## 10. Three smaller numerical inconsistencies

- **Host phase boundaries.** `compute_phase_summary`, `TimelineFilters::indices` and counter filtering use half-open phases. `HostProjection::window` passes the same endpoints to `src/bench/host_trace.rs::window`, which includes both. With markers at 10, 20 and 20 microseconds a host reading at 20 contributes to the first, zero-length and final phases. This can give a phase a peak from its successor. Use a phase-specific half-open projection or explicitly distinguish shared boundary readings for deltas from gauges inside a phase. The inclusive helper itself documents its choice.
- **Percentile rounding.** `src/sidecar.rs::linear_percentile` rounds the interpolated result. For sorted values [0, 0, 0, 10], p95 is 8.5, which rounds to 9. The computed fractional position times 10 is 8.499999999999996 and rounds to 8. Use integer hundredths and i128 weighted sums with explicit tie handling. The comment and `reference/measure-harness.md` also say bench and sidecar share this function, but the only production callers found are the two lines of the sidecar stat view.
- **Stall maxima.** `stall_totals_ns` seeds each maximum with zero. Signed counter records are accepted by the FIFO codec. A stream with `@io_wait_ns=-9` then `@io_wait_ns=-2` reports 0, a value never observed. Negative waits are questionable data, but the view promises the observed maximum. Initialize from the first observation or diagnose invalid waits explicitly.

## 11. A successful all-iteration query skips the promised child provenance

**Low.** Under Selecting a child, `docs/commands/measure.md` describes a stderr header with argv, PID, launch offset, wall and abnormal ending. `BenchRun::print_header` in `src/sidecar_cmd/bench.rs` returns after the count and common child index for a multi-iteration `--run all`. `warn_capture` only handles capture damage and clocks. An iteration with a signalled child and intact capture can therefore contribute raw data with no indication of its ending. Comparisons call only `warn_capture` too. Emit a compact labelled line per selected child, or document those views' narrower headers.

## Structural observations

- **Phase views repeatedly scan full histories.** At the declared caps, 10,000 phases times 100,000 samples means a billion timestamp checks per side in `compute_phase_summary`. Host windows can add another billion. Comparison repeats the work on both sides. `Timeline::durations` also searches the remaining suffix for each unmatched start. Build one chronological projection per stream, walk the sample and host arrays once per child, and pair starts with FIFO queues per base name. Preserve arrival order for equal timestamps and raw output. `Source::calls` always returns an empty vector, so the closed library-call branches currently add complexity without serving a stored script-bench child.
- **Cleanup consumes descriptors proportional to depth and backlog.** `private_cleanup::Directory` holds both an O_PATH descriptor and an open ReadDir for every ancestor. A deep tree can reach EMFILE on every retry before any leaf is removed. Separately, `Store::classify` retains a flock descriptor for every free durable record. If a backlog of free owners alone fills the descriptor table, later opens become possibly held unknowns. `owner_kept` then keeps every free owner and the next scan can repeat without progress. Test under a small descriptor budget. Separate inventory from bounded reclamation claims with revalidation under the serial flock, and bound the open traversal stack while preserving mount and identity checks.
- **Health can discard per-path capacity readings.** `src/host/storage.rs` deliberately keeps quota effects from each fstatvfs. `src/health.rs::probe` groups by mount ID and retains only the first Space. If two store roots on one mount report different available space, their order decides whether pressure is reported for both. Preserve per-store readings through evaluation and group only compatible findings for display.
- **Native FIFO paths meet a narrower lease format.** The FIFO creation and environment code support filesystem bytes as described in the harness reference. However, `Resource` in `src/reservations/store.rs` derives JSON serialization for PathBuf fields. A UTF-8 scratch alias resolving to a non-UTF-8 directory fails record serialization before FIFO creation. The same applies to a mutation claim on a non-UTF-8 entry. Distinguish the transport guarantee from end-to-end path support. A lossless native path representation would need to keep reading the existing records.

I found no separate wire grammar or canonical round-trip defect in `crates/marker-fifo`. The stop discrepancy arises after decoding. I also found no independent counting error in the normalized CPU lists, sibling partition check or visible cgroup quota fold under their documented fallback rules.
