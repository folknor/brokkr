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

## BEN-036 - A run refused before it is sent to a results server fails without its ID

Reported from: work on printing run IDs as short prefixes.

`Outbox::publish` in `src/bench/outbox.rs` validates the document before
anything else. `RunDocument::validate` answers texts that name no run, such as
a refused document format or field, and the `From` in `src/bench/evidence.rs`
turns that into a bare `DevError::Database`. The message then says neither
which run it was nor that it was not stored, while `docs/commands/bench.md`
says a run that can't be stored fails the command naming its uuid whole. A
local store refusal does name it, since it goes through
`publication::publish`.

It takes a configured results server and a document the runner built that its
own validation refuses. A failed run has already had its ID printed; a
completed one has not.
