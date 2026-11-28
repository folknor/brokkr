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

## Convention gates

## Cargo integration and launch

## Lock, process and reservations

## Host and output

## Bench, stores and results

## Worktree, deps and crit

## Visual projects and datasets

## BUG-188 - The build gate publishes expiry before its hook runs

Sites: `src/test_runner/plan.rs`.
`BuildGate::wait` publishes `Expired` and wakes waiters before it runs the expiry hook, so a second waiter can see the terminal state and admit a permissive child before the first waiter records supersession.
Reported by: wave 15 fixer (lateral).

## BUG-189 - Some readers still open by name before checking the file type

Sites: `src/preflight/digest.rs`, `src/build_info/companion_targets.rs`, `src/runnables.rs`, `src/launch/probed.rs`, `src/litehtml/compare.rs`, `src/litehtml/reference.rs`, `src/sluggrs/cmd.rs`, `scripts/litehtml-prepare/prepare.js`.
The digest cache read and its lock open, the companion manifest read in the build script, `snapshot_executable`'s build source and `Probe::finish`'s receipt read all open with a blocking open, so a FIFO swapped in can wait there. Litehtml and sluggrs open layout and PNG files before their size checks, so a FIFO can block the parent after the child limit expired, and the litehtml reference checks leave a stat-to-open race. `writeFixtureHtml` reads symlink targets as strings, so a UTF-8 output link can lead to a non-UTF-8 target.
Reported by: wave 15 fixers (lateral).

## BUG-190 - The test output fallback can replay malformed Cargo lines

Sites: `src/test_runner/output.rs`.
`filter_test` replays the whole captured stdout when it sees a generic `FAILED` marker with no parsed failures or count, so the raw fallback can include Cargo-looking lines the JSON parser now declines to echo.
Reported by: wave 15 fixer (lateral).

## BUG-191 - An unknown publication outcome can hide the final refusal

Sites: `src/bench/publication.rs`.
For an unknown outcome the diagnostic uses the most recent uncertain message, even when a different final error stopped the attempts, so the reason that ended the retries can go unreported. Runs and marks share the selection.
Reported by: wave 15 fixer (lateral).

## BUG-192 - A large dirty listing fails capture before the dirty refusal

Sites: `src/worktree.rs`, `src/git/tree_state.rs`.
Worktree admission reads Git status through the capped capture before either inventory, so a big enough dirty listing fails on the cap instead of reaching the usual dirty-tree refusal.
Reported by: wave 15 fixer (lateral).
