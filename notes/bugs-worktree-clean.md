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

## WTC-003 - A new cut can admit a different clean commit under the requested ID

Reported from: worktree-clean.

**High, incorrect provenance.** `docs/commands/run.md` promises a historical build of REF. `reference/crit.md` depends on the revision admitted into the slot when naming an automatic baseline.

`Worktree::create` resolves A and gives it to Git. A successful post-checkout hook can leave the new checkout clean at B, for example by resetting it to another commit before returning success. The fresh path goes straight from the Git mutation to `admit`. Only the reuse path calls `complete_at` to compare full IDs. `admit` receives a short ID for diagnostics, reads status against the checkout's own HEAD, furnishes links and scans LFS at that HEAD. The seed also asks about that HEAD. The returned worktree still carries A's subject and abbreviation. In `src/crit_cmd/mod.rs`, `live_check` is absent for a pinned commit, so a measurement of B can be published under A. This occurs before the build starts and needs no concurrent editor.

Make the expected full commit part of admission for every path. Check HEAD around the status and admission reads before declaring the cut complete. Test a successful hook that leaves another clean HEAD and require refusal before the build, bookkeeping touch or baseline publication.

## WTC-004 - Historical commands lose the invoking directory inside a repository

Reported from: worktree-clean.

**High, wrong build or failed discovery.** The worktree section of `docs/commands/run.md` explicitly says that running with `--commit` from the original checkout works when the slot was cut from a repository subdirectory. `src/worktree.rs::isolated_target_dir` repeats this distinction for direct commands inside slots.

`Detection::load` uses cwd as the build root. `context::with_worktree` passes it through `BuildRoot::at_commit`. Git checks out the entire repository at `checkout_in(git_root, slot)`, and both returns from `Worktree::create` set `path` to that top level. `BuildRoot::as_path` returns it unchanged. Nothing carries the original repo-relative suffix into the closure or tree policy. The basename used to name the checkout directory does not select a subtree within it.

For a repository with a standalone Rust package in `tools/client` and no root manifest, live discovery from that package works. Historical discovery looks for a manifest at the Git root of the slot. A root package with a target of the same name can instead silently supply the wrong program. The slot also derives external siblings from the live build directory's parent, while the manifest scan reasons from the repository root.

Represent the Git checkout root, build directory relative to it, and live origin separately. Keep Git operations and registration at the checkout root. Apply Cargo discovery, lockfile layout checks and tree policy to the corresponding historical build directory. Test a nested standalone package and a root package sharing its target name.

## WTC-005 - A partial Criterion run can replace a good baseline

Reported from: worktree-clean.

**High, lost or mixed results.** The empty-runs section of `docs/commands/crit.md` says a measured benchmark that failed to save refuses publication. `reference/crit.md` explains that Criterion can log write errors and still succeed.

`src/crit_cmd/store.rs::saved_results` enters its comparison only for a directory named `new` that already holds a regular `estimates.json`. Consider one fully saved benchmark and a second with a fresh `new/sample.json` whose estimate could not be created. The second is skipped entirely. The tree passes type validation, the count is one and `measure_staged` publishes it. With `--replace` the former complete home is discarded. During extension a partial copy can also leave a mixture of old and new files. A missing estimate and a truncated estimate have different outcomes despite both being failed writes.

Recognize direct evidence from any of the expected scratch files and require the full matching set once evidence exists. Preserve genuine benchmark path components named `new` without direct result files. Also validate the projected generation before publication. Extend `only_results_saved_from_this_runs_scratch_count` with one good result and each possible missing scratch file on a second result. Verify the prior home survives both merge and replacement failures.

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

## WTC-013 - Criterion config capture mixes observations

Reported from: worktree-clean.

**Criterion config capture mixes observations.** `reference/crit.md` describes a single config observation shared by the probe and digest. In `src/crit_cmd/stamp.rs::record_cargo_configs`, the home check calls `no_config_candidate` after the compiler probe. If a separate Cargo home config existed during capture and disappears during the probe, the stamp says `(absent)` despite the captured tree and probe using that file. Record absence in `ConfigLocation` at selection time, along with read failures. The separate `check_criterion_home` and capture paths also allow a failed config read or merge to skip verification of a forced home. A transient read failure that clears before Cargo opens the config leaves the staged destination unverified.

## WTC-014 - The retention overage notice is narrower than documented

Reported from: worktree-clean.

**Retention's overage notice is narrower than documented.** `docs/brokkr.toml.md` says overage is reported on every run where it is exceeded. `context::with_worktree` calls `enforce` exclusively from the cut hook. A pinned slot that prevented eviction on one cut can leave the checkout over limit through arbitrarily many reuses with no further notice. The same document correctly limits actual eviction to growth. Clarify the notice frequency separately from removal policy. The comment in `enforce` saying zero maps to the default also disagrees with the documented load error.

## WTC-015 - Crit discovery rescans every target per target

Reported from: worktree-clean.

**Discovery does repeated work.** `src/crit_cmd/discover.rs::discover` sorts targets by name, then `index` scans the entire vector to count matches for each target. Grouping adjacent equal names gives the same selectors in one pass. This is an optimization, with no observed selection error.

## WTC-016 - The dataset guide gives two answers for unpinned inputs

Reported from: worktree-clean.

**The dataset inventory guide gives two answers for unpinned inputs.** `docs/brokkr.toml.datasets.md` says an unpinned input prints its actual digest, then says plain inventory shows a cache miss as present and unhashed. `DigestWork` with `CacheMiss::Skip` cannot supply an uncached digest. Qualify the first statement by cache availability or hashing mode.

## WTC-017 - Slot reuse accepts a standalone repository at the requested commit

Reported from: a fixer working on worktree removal.

Reusing a current slot checks the cut marker and HEAD in `complete_at` in `src/worktree.rs` without establishing that the checkout belongs to the origin. A standalone repository that replaced the slot's checkout and sits at the requested commit is therefore admitted and built from. The removal paths now share an ownership check that recognizes this case.

## WTC-018 - An unreadable gitfile stops a worktree purge partway

Reported from: a reviewer.

In `src/worktree.rs`, an I/O error reading a checkout's `.git` file, or an oversized one, still propagates out of the purge, so the checkouts after it are never considered. A `.git` whose ownership cannot be identified is already kept with a reason while the purge continues.
