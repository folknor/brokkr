# Defects in locking, processes and reaping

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

## PRC-034 - The hard kill's clean-up advice does not say which directory

Reported from: work on the global `-C DIR` option.

`brokkr kill --hard` ends with "follow up with `brokkr clean` to wipe
scratch" (`hard_kill` and what it calls, `src/lock_cmd.rs`), wherever the
killed command was running. With `--project NAME`, `--all`, or a second
checkout of the same project key, the reader's directory is not the killed
command's. Following the advice then cleans the wrong scratch and leaves the
right one. The holder's record has its state root, which the message could
name. The "Hard kill" section of `docs/commands/measure.md` gives the same
advice.

It takes a hard kill of a holder that was started under another state root.
