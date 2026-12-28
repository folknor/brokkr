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

## WTC-019 - An exported GIT_DIR redirects brokkr's git reads

Reported from: work on peer build facts and on interrupted worktree cuts.

brokkr passes the caller's environment to every Git child
(`ChildPolicy::plain_command` in `src/process/spawn.rs`, and `run_read` and
`fold_nul_records` in `src/git/command.rs` set only the working directory).
Git takes the repository, checkout and index from `GIT_DIR`, `GIT_WORK_TREE`
and `GIT_INDEX_FILE` ahead of the directory it runs in. A read meant for a
`--commit` worktree or for another checkout can then answer for the repository
the variables name. That bears on the install stamp, worktree admission, bench
commits and the peer build variables alike.

With `GIT_DIR` and `GIT_WORK_TREE` set, the reads in `Worktree::admit`
(`verify_checkout`, `TreeState::read_worktree`) answer for the live checkout,
so a `--commit` run refuses with a wrong HEAD or "is not a Git checkout root"
and leaves a finished, marked slot. The dirty questions that retention and
stale replacement ask are answered from the live tree too, which can call an
edited worktree clean.

It takes a caller that exports these variables, such as a Git hook or an alias
running brokkr. The cut's own `git reset --hard` already drops them
(`REPOSITORY_ENV` in `src/worktree/cut.rs`).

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
