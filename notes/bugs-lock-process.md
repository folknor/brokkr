# Defects in the lock, the rustc guard, processes and output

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

## PRC-032 - The hygiene page documents lock refusals that no command can give

Reported from: work on the lock queue and on the lock event stream.

`docs/commands/check.hygiene.md` says under "Queue" that "An immediate attempt
refuses while a live waiter is ahead", and its refusal table has two rows for
a command that doesn't wait: one for a held lock and one for queued commands.
No command makes an immediate attempt. `FlockWait::NonBlocking` and
`try_flock` in `src/lock/hold_protocol.rs` are compiled for tests only, and the
comment there says no command refuses at once. `AcquireRefusal::Busy` and
`QueueBusy` (`src/error.rs`) come from nowhere else, and `admit_nonblocking`
in `src/lock/queue.rs` serves only that path.

A reader looks for a refusal that never comes. Either the page loses the
sentence and the two rows, or the test-only path and its refusals go with
them.

## PRC-033 - The lock run page says no brokkr command runs beside it

Reported from: work on the lock queue.

`docs/commands/lock-run.md` opens with "runs any command under the global
brokkr lock, so no brokkr command runs beside it". That is true only of
commands that take the lock. Commands that take none (`brokkr lock`, `kill`,
`history`, `results`, `man`), a live `brokkr serve`, and the cheap phases a
waiting `brokkr check` runs before it queues all run beside it, on every
`lock run`.
