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

## BEN-016 - Two bench descriptions disagree with the implementation

Reported from: bench-run.

**Two descriptions disagree with the implementation.** Hotpath capture in `docs/commands/bench.md` says nothing bounds the whole run against the remote limit. Destination and `Attempt::iterate` describe and implement a failed prefix at that limit. The module comment in `src/bench/external.rs` says relative lookup uses the child's working directory. Measured calls resolve from the project root before spawning in the private work directory, as the command and resource docs specify.

## BEN-026 - A successful all-iteration query skips the promised child provenance

Reported from: measurement.

**Low.** Under Selecting a child, `docs/commands/measure.md` describes a stderr header with argv, PID, launch offset, wall and abnormal ending. `BenchRun::print_header` in `src/sidecar_cmd/bench.rs` returns after the count and common child index for a multi-iteration `--run all`. `warn_capture` only handles capture damage and clocks. An iteration with a signalled child and intact capture can therefore contribute raw data with no indication of its ending. Comparisons call only `warn_capture` too. Emit a compact labelled line per selected child, or document those views' narrower headers.
