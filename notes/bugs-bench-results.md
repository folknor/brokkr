# Defects in storing, publishing and showing bench results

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

## RES-014 - Legacy and script runs can pair

Reported from: bench-results.

`legacy-` is only a name prefix. The pairing projection in `crates/bench-store/src/pairing.rs` includes neither origin nor brokkr_version. A timing script with the same name and bound keys can pair, including after a rename. `docs/commands/results.md`, Legacy history, says they can. Account for existing stored keys and rename behavior before changing this projection.

## RES-025 - Invocation reads keep a copy of the whole plan per cell

Reported from: bench-results.

Invocation reads also retain every child, sample and duplicated plan. A plan with two competitors, many workloads and one round repeats the entire build matrix in every cell. Both stored plan bytes and decoded plan storage can grow quadratically in workload count. Keep the ability to recover the whole plan from any run, but consider interning the immutable plan and streaming per-cell projections into the summary.
