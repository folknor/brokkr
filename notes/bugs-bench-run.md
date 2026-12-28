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

These were found by reading the source while other work was done. The examples
are cases derived from the code, not observed failures.

## BEN-033 - Two docs describe a script bench's children too broadly

Reported from: work on validating bench params with the built program.

`docs/commands/measure.md` opens by saying the sidecar attaches to every child
a script bench launches. The children of `preflight()` and `validate_built()`
get no sidecar and no marker FIFO; only an iteration's do.

`docs/commands/run.md`, in the paragraph on stopping `brokkr bench` children
("preflight children included"), is right about the behaviour but should also
name the children of `validate_built()`, which are stopped the same way.

Each needs a one-line rewording.
