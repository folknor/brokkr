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

## CHK-039 - A failing run log can make the nextest engine thread wait on the console

Reported from: work on reporting whole failure messages.

The engine's thread calls `ConsoleSession::error_in_log` and `detail`
because they take no console lock, as the module doc of
`src/check_cmd/nextest_lane/report.rs` says. If the log append fails,
though, `report_log_failure` in `src/output/console.rs` calls
`render_shutdown_warning`, which tries the renderer lock for about a second
and then writes to stderr, and that write can block.

It takes a run-log write error, such as a full disk, together with a stalled
terminal or pipe. The engine could then age tests that have already finished.

## CHK-041 - Grouping two readings of a mount can lose the low-space warning

Reported from: work on rounding byte counts and free shares.

`group` in `src/health.rs` merges readings that agree within one percent of
capacity and keeps the one with the fewest available bytes, not the lowest free
share. With readings of 1000 of 10000 units (10.0%, no warning) and 1001 of
10100 (9.91%, warning), the first is kept in either order, and `brokkr check`
and `brokkr env` print no warning, though the function's comment promises that
drift across the threshold still warns.

It takes stores on one mount whose probes report different capacities as well
as different free space, such as a filesystem whose reported size moves or
nearly equal quotas. Comparing the shares by exact cross multiplication would
fix it.

## CHK-042 - `brokkr env` can fold away a reading below the build floor

Reported from: work on rounding byte counts and free shares.

`storage_lines` in `src/env.rs` prints `(same mount)` for a row whose reading
agrees within one percent of capacity with the row printed above. If the first
row is at 5.2% free and the second at 4.8%, the second folds and its note that
it is below the 5% build admission floor is not shown.

It takes free space or a quota that differs between two configured trees on one
mount, across the floor.
