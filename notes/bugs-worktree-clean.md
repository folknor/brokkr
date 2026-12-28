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

## WTC-020 - Removing a clean worktree can drop commits made in it

Reported from: work on interrupted worktree cuts.

Eviction (`src/worktree_record.rs`) and stale replacement (`Worktree::create`
in `src/worktree.rs`) ask only whether `git status` is clean. Work committed on
the worktree's detached HEAD leaves the status clean, and removing the
registration removes the HEAD and reflog that kept that commit reachable, so a
later `git gc` can delete it. `docs/brokkr.toml.md` (`worktree_keep`) promises
only that uncommitted work is kept.

It takes someone committing inside a brokkr worktree without a branch, then
another cut that evicts it or a retry that replaces it. A HEAD that is neither
the slot's commit nor reachable from a ref would be the test.

## WTC-021 - An exported pathspec mode makes the blob and index lookups fail

Reported from: work on keeping the caller's repository variables out of
brokkr's Git commands.

The `ls-tree` and `ls-files --stage` lookups in `src/git/tree_state.rs` pass
`--literal-pathspecs` and inherit the caller's pathspec modes. With
`GIT_GLOB_PATHSPECS=1` or `GIT_ICASE_PATHSPECS=1`, Git refuses the combination
and exits 128. A failed lookup reads as no match, so a tree edit brokkr made
itself is not recognised as its own and the tree can count as dirty. The Git
refusal was reproduced with git alone, the effect in brokkr was read from the
code.

`git_command` leaves the pathspec modes inherited on purpose, as the caller's
settings (`GIT_REPOSITORY_ENV` in `crates/child-env`). `outside_path_deps` in
`src/worktree.rs` sets them to 0 for its own read, which these lookups could do
too.

It takes a caller that exports one of these variables, or a Git alias run with
the matching global option, such as `git --icase-pathspecs ALIAS`.
