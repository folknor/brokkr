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

These were found by reading the source while other findings were resolved. The
examples are cases derived from the code, not observed failures.

## BEN-031 - A FIFO warning is printed before the stop marker beside it is acted on

Reported from: work on the stop decision at a child's exit.

`SidecarFifo::drain` in `src/sidecar.rs` calls `console.warn` when it rejected lines or a read failed, and only then returns that it found the stop marker. The drain of a tick runs on the thread that supervises the measured child. So the child is stopped after the warning is written, and its wall ends at the exit brokkr sees after that. If the terminal or the pipe behind stdout is slow, the wall grows by that time.

It takes one malformed line in the same drain as the stop marker, while the child still runs. A malformed line in any other tick delays that tick's deadline and shutdown checks the same way. An exit brokkr has already seen isn't affected, since it fixed the wall.

The line for the stop marker itself had the same problem, and is now printed after supervision returns.

`warn_if_truncated` already names both causes once per child when the capture closes, the count of rejected lines included. So the warning in `drain` for rejected lines can go. The read error's text isn't kept in the capture, so carry it there and print it at the close.
