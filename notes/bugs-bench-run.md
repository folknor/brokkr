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

## BEN-003 - The stop decision races the leader's exit in both directions

Reported from: measurement.

**High.** `docs/commands/measure.md` says a marker written before exit still wins. `docs/commands/bench.md` says a descendant's marker after the child exited stops nothing. The outcome determines whether the iteration passes and whether a nonzero exit is hidden by `stopped_at`.

- **Missed stop.** In `src/output/child.rs::supervise_child_with_stdout`, a tick calls the observer before `child.try_wait()`. Let the observer drain an empty FIFO. The leader then writes the requested marker and exits before the wait. The successful reap breaks the loop directly. There is no exit observation on this branch, even with a pidfd. In `src/sidecar.rs`, `OpenCapture::pump` and the final drain both pass no stop spec. They can retain the marker but cannot change the ending. Even exit 0 fails the required stop.
- **False stop.** Let a leader exit nonzero without the marker. While the supervisor is descheduled, a descendant holding the borrow writes the matching process marker and exits. The pidfd exit wake still calls the observer with the stop spec. `SidecarFifo::drain` tests the name and absence of a call tag. It has no writer identity or exit cutoff. `stop_at_marker` can report a successful stop for this failed leader. The clock check runs later and cannot undo that decision.

Give all exits one decision point and preserve the first observed end. Exercise both schedules with a controlled observer and a barrier around the wait. An extra drain alone cannot establish which process wrote a line. If the exact distinction is required, the stop protocol needs a leader-specific acknowledgement or equivalent evidence. Otherwise document an observable cutoff and use it consistently for all wait paths. Keep the later evidence drains separate.

## BEN-014 - Rounds reread the shared library per bench

Reported from: bench-run.

**Rounds reread the shared library per bench.** `rounds::plan_invocation` calls `prepare_bench` per target, and `freeze` calls `Library::read` afresh each time. Two competitors can compile different versions of the same helper if it changes during preparation, even between the first and second validators. Each individual frozen copy is stable thereafter. The contract suite already caches libraries by path. An invocation-wide source cache would avoid this extra axis of variation and repeated compilation.

## BEN-016 - Two bench descriptions disagree with the implementation

Reported from: bench-run.

**Two descriptions disagree with the implementation.** Hotpath capture in `docs/commands/bench.md` says nothing bounds the whole run against the remote limit. Destination and `Attempt::iterate` describe and implement a failed prefix at that limit. The module comment in `src/bench/external.rs` says relative lookup uses the child's working directory. Measured calls resolve from the project root before spawning in the private work directory, as the command and resource docs specify.

## BEN-019 - Hotpath parsing can allocate tens of GiB for a small stored report

Reported from: measurement.

**High for result readers.** The report limits in `docs/commands/bench.md` are 16 MiB per report and 128 MiB per run. A captured JSON object can fit comfortably while its parsed representation exhausts memory.

In `src/hotpath.rs`, `parse_functions_section` reads one section description. `parse_function` copies that whole string into every retained row. A 1 MiB description and 20,000 entries shaped like `{"name":"f","calls":1}` occupy under 2 MiB in compact JSON but require about 19.5 GiB just for those copies. Each row is accepted. `src/bench/results/single.rs` and `compare.rs` parse before rendering. A small top count and the cell display limit in `src/hotpath_fmt.rs` do nothing to bound this cost.

Own the description once per section. The table and diff already take it from the first row only. Keep the row data separate from section metadata and test that adding rows cannot multiply the description's storage. This is an allocation defect in the reader, independent of the serialized budget.

## BEN-022 - VmHWM is not carried monotonically

Reported from: measurement.

**Medium.** The sample field contract explicitly promises monotonic `hwm`. In `src/sidecar.rs`, `parse_proc_status` starts at zero and `read_proc_metrics` copies the current value. The supervisor pushes it unchanged. Both directions of `src/bench/evidence.rs` copy it verbatim. A successful status read without VmHWM after a reading of 8192 yields 0. A child switching process images can also supply a smaller reading. The peak over the whole run can still be correct while `--samples`, filters and statistics see the regression.

Carry the observed maximum per child when accepting a sample. Test 8192, missing, 1024, 9000 and reset the state for the next child. Clarify how a missing field interacts with the generic zero fallback.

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

## BEN-029 - Health can discard per-path capacity readings

Reported from: measurement.

**Health can discard per-path capacity readings.** `src/host/storage.rs` deliberately keeps quota effects from each fstatvfs. `src/health.rs::probe` groups by mount ID and retains only the first Space. If two store roots on one mount report different available space, their order decides whether pressure is reported for both. Preserve per-store readings through evaluation and group only compatible findings for display.
