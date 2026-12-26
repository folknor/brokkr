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

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

`notes/later.md` covers the wider terminal width and escaping policy.

## PRC-031 - Child lifecycle ownership is solved twice, in two different ways

Reported from: process-output.

The test-runner lifecycle mutex and the ordinary supervisor's waitid protocol solve related ownership problems differently. The most useful structural change would be a single owner for child identity, waitability, group-delivery capability, pipe-worker startup and terminal observation. Keep command policy separate. A successful wait, a complete capture, a verified group cleanup and a chosen measurement ending are independent facts. Collapsing them into one exit verdict is what lets several failures above disappear.
