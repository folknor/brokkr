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

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## WTC-006 - The rustdoc validation lane bypasses capacity admission

Reported from: worktree-clean.

**Medium.** `docs/commands/clean.md` and `reference/clean.md` cover validation builds and their prepared target and intermediate directories. `src/check_cmd/diagnostics.rs::doc_args` starts its command with `doc`. The phase runs it through `output::run_cargo` and `src/output/child.rs::run_captured_limited_unsetting`, which calls `check_prepared_cargo`.

In `src/disk_gate.rs::check_cargo`, the guard handshake recognizes `doc`, but the next predicate, `is_cargo_build`, recognizes `rustdoc` and omits `doc`. The function returns before querying either destination. A rustdoc-only check can therefore start writing below the byte floor or with no available inodes. A prior phase on another filesystem cannot cover this launch.

Use one classification for compiling Cargo verbs with explicit differences for install and guard policy. Test the actual argument vectors produced by diagnostic phases against a low-space probe, including a separate intermediate directory.

## WTC-010 - Maintenance ignores a stop between removals and loses removal failures

Reported from: worktree-clean.

**Medium.** `docs/commands/clean.md` says an interrupt stops before the next removal and a failed removal contributes to an error exit. The normal cleaner, isolated-target loop and worktree purge have explicit stop checks. The earlier maintenance pass does not.

In `src/maintenance.rs::run` the visitor starts another mutation for each candidate without checking shutdown. Neither `Mutation::claim` nor its file and directory removal methods perform that check. A stop during one large removal therefore permits further removals before dispatch reaches the cleaner. Separately, an ordinary deletion error only emits a warning. It sets neither `kept` nor a scan error and contributes no failure count. With one failed unlink, no successful removals and otherwise complete scans, the function returns false. Dispatch passes that to `cmd_clean`, which can print `nothing to clean` and succeed.

Return a maintenance outcome carrying interruptions, failed removals and reported activity separately. Check for stop before each new removal. Preserve best-effort recovery on other commands while feeding explicit clean's failure summary. Test an injected stop after the first candidate and an unlink failure after successful enumeration.

## WTC-012 - Digest parsing accepts signs where a hex digit is required

Reported from: worktree-clean.

**Low, configuration contract.** `docs/brokkr.toml.datasets.md` requires exactly 32 hex digits. `src/preflight/digest.rs::parse_hex` checks byte count and calls `u8::from_str_radix` separately on each two-byte string. That parser accepts a leading plus. Sixteen repetitions of `+f` therefore parse as sixteen bytes of value 15 and serialize as sixteen repetitions of `0f`. The same helper also reads cache digests.

Check each input byte for ASCII hexadecimal membership before decoding. Cover a sign at the beginning and in a later pair alongside valid mixed case. Tightening config admission would affect previously accepted values, so account for the config compatibility contract before changing the reader.

## WTC-015 - Crit discovery rescans every target per target

Reported from: worktree-clean.

**Discovery does repeated work.** `src/crit_cmd/discover.rs::discover` sorts targets by name, then `index` scans the entire vector to count matches for each target. Grouping adjacent equal names gives the same selectors in one pass. This is an optimization, with no observed selection error.

## WTC-016 - The dataset guide gives two answers for unpinned inputs

Reported from: worktree-clean.

**The dataset inventory guide gives two answers for unpinned inputs.** `docs/brokkr.toml.datasets.md` says an unpinned input prints its actual digest, then says plain inventory shows a cache miss as present and unhashed. `DigestWork` with `CacheMiss::Skip` cannot supply an uncached digest. Qualify the first statement by cache availability or hashing mode.
