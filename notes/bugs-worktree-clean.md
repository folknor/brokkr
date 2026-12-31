# Defects in worktrees, clean, digests and crit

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

## WTC-022 - An exported pathspec mode fails `--commit` at lockfile seeding

Reported from: work on reading Git paths under any pathspec mode.

`tracked()` in `src/worktree_lock.rs` runs
`git ls-tree --name-only HEAD -- Cargo.lock` with the caller's pathspec modes.
Under `GIT_ICASE_PATHSPECS=1` git exits 128 on it, and the error fails every
`--commit` run that reaches lockfile seeding. Git's refusal was reproduced with
git alone, the effect in brokkr was read from the code. `GIT_GLOB_PATHSPECS=1`
probably does the same and was not tried on this command.

The other path lookups pass `git::DEFAULT_PATHSPECS`, which this one could do
too, through `run_read`.

It takes a caller that exports the variable, or a Git alias run through
`git --icase-pathspecs`.
