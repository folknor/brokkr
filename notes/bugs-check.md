# Defects in brokkr check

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

These were found by reading the source while other work was done. The examples
are cases derived from the code, not observed failures.

## CHK-043 - A panic in the watchdog thread leaves a run without its ceiling

Reported from: work on reading the fired deadline before the guard drops.

`t.join().ok()` in `src/check_cmd/watchdog.rs` drops a panic of the watchdog
thread. The run goes on with no time ceiling enforced by that thread, and
nothing says so.

It takes a panic in the watchdog's poll or fire code.

## CHK-044 - `check --script NAME` can pass on a half-written file

Reported from: work on textlint selections that meet an interrupted repair.

`brokkr check --script NAME` runs no gremlin repair, and the early pass
(`judge_selection` in `src/check_cmd/preflight.rs`) defers to the locked run
only when a Cargo config is owed one. A script can then read a file that holds
neither version of an interrupted repair, and pass. A textlint selection
refuses such a file since its scan checks for it.

It takes a brokkr that died in the middle of a repair, and then a script
selection before the next full `brokkr check`.
