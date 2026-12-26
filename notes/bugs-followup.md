# Defects found while resolving the hunt's findings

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

These come from agents that read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## FUP-001 - One unreadable destination refuses every new copy install

Reported from: a reviewer.

A first-time copy in `src/install_step/mod.rs` now inspects every destination in the registry, not only the nested ones, because a bind mount can alias any of them. `live_overlap` refuses when a recorded destination cannot be read. One stale network mount or one directory the user can no longer enter therefore blocks an unrelated new copy that installed before this check existed. Distinguish a destination whose identity could matter to the new one from one that merely cannot be read, and consider what evidence an unreadable destination leaves, such as the identity stored in its receipt. If the refusal must stay, it should name the destination and say how to retire its record.

## FUP-002 - The test runner takes a direct harness path as text

Reported from: a reconciler working on native paths in diagnostics.

Spawn, wait and subprocess errors now keep the executable's native bytes through `Program` in `src/error.rs`, and render them escaped. `src/test_runner/run.rs` still receives a direct harness path as text, so its wait errors neither escape controls nor preserve invalid bytes. A target directory whose name holds a newline or an invalid byte splits or garbles that error.
