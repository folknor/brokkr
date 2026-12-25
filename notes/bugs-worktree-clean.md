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

## WTC-001 - Dataset names and OSC keys can redirect routine pbfhogg cleanup

Reported from: worktree-clean.

**High, unrelated data loss.** The ownership sections of `docs/commands/clean.md` and `reference/clean.md` limit this sweep to constructed scratch names. `docs/brokkr.toml.datasets.md` explicitly accommodates names with separators and preserves nonnumeric OSC keys.

`src/config_parts/hosts.rs::validate_datasets` constrains snapshot keys and polygon names. Dataset names remain strings, as do OSC keys through `src/datasets/registry.rs::SequenceKey`. In `src/clean/layout.rs`, `scratch_dir_with_dataset` joins the whole formatted string and `merged_pbf_cache` interpolates the OSC key into another join. Neither proves it has one filename.

For example, take scratch at `project/scratch`, an existing `scratch/geocode-west/`, and a single dataset named `"west/../../archive"`. The directory candidate is `scratch/geocode-west/../../archive`, which reaches `project/archive`. The intermediate directory must exist. Even a simple `"west/tiles"` can nominate a nested directory inside an existing tree. A sequence key containing a slash similarly lets a merged-cache candidate name a file under another directory, subject to the fixed suffix.

`clean_scratch` passes these paths to real removals. `Inputs::sparing` protects configured inputs, and `reservations::guard::Operand::open` checks that its pinned parent reaches the named entry. Neither establishes that the parent is scratch. An unrelated archive with no reservation, configured input or backup goes through.

Construct a typed single filename at the cleanup boundary and skip unrepresentable legacy names with a warning. Keep the existing config language. Test both constructors with slash-bearing keys, including an existing intermediate component, and assert that every accepted candidate has exactly the designated parent.

## WTC-002 - A standalone Git repository looks like an abandoned checkout to purge and eviction

Reported from: worktree-clean.

**High, unrelated repository loss.** `docs/commands/clean.md` and `docs/brokkr.toml.md` promise to keep checkouts belonging to another repository, including legacy siblings.

In `src/worktree.rs`, `victim` uses `git_file` to determine foreign ownership. The latter calls `read_regular` with leaf links rejected. In `crates/fs-regular/src/lib.rs` a directory returns `Ok(None)`. Consequently a normal standalone repository with a real `.git/` directory produces the same verdict as a missing gitfile. A valid separate-git-dir file outside the specific `worktrees/NAME` shape also returns `None`.

Consider a standalone copy at `.brokkr-worktree-foo-abcd` beside checkout `foo`. Its name qualifies, its own Git directory is ignored, and the origin's registrations have no such entry. `remove_legacy` passes false to `remove_checkout`, which recursively removes the entire copy, including its object database. No uncommitted changes are required for loss. A replacement standalone repository at a slot's checkout path can also pass retention's clean status test. That status is from the foreign repository itself.

Separate absent metadata from evidence of another or indeterminate repository. Keep a real Git directory and any unsupported gitfile shape unless ownership is established independently. Exercise both layouts, a separate Git directory, and a genuinely absent gitfile with a surviving origin registration. Check that refusal precedes target deletion.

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

## WTC-007 - A partial worktree inventory can discard all confirmed candidates

Reported from: worktree-clean.

**Medium.** The ownership section of `docs/commands/clean.md` promises to use confirmed entries from a partial worktree listing. `ScanErrors::matching_dirs` does preserve individual successful entries, but the surrounding functions undo that behavior.

In `src/worktree.rs::list_at_with_scan`, after collecting current slots, a failed open of the earlier key or a single error reading a legacy gitfile returns through `?`. In `list_for_clean`, a failure opening the live checkout's parent for legacy siblings also discards all container slots. `cmd_clean` absorbs the error and substitutes two empty vectors. A readable current slot beside an oversized legacy gitfile can thus yield a failure followed by a zero-worktree summary, and the confirmed slot is never considered. Retention uses the same all-or-nothing listing.

Accumulate results and scan errors per key, sibling directory and legacy entry. Keep an uncertain slot, report the first failure with its path and preserve confirmed candidates. Test one good current slot with each independent legacy failure and check the count as well as the candidate list.

## WTC-008 - The old checkout key defeats the new key's filename length handling

Reported from: worktree-clean.

**Medium.** `checkout_dirs_at` truncates the readable stem of the current key to fit a 255-byte component. The old key still appends nine bytes to the entire name. For a legal 247-byte checkout basename on such a filesystem, the current key fits and the old key is 256 bytes.

On a first cut, `reusable_legacy_slot` calls `directory_present` on the old key. The resulting name-too-long error propagates before Git can create the current slot. Listing also probes the impossible old name and loses current results as described in WTC-007. This is independent of overall path length.

Treat a legacy component the container filesystem cannot represent as an impossible historical location there. Keep the original legacy spelling wherever representable. Test 246 and 247 byte names, including a multibyte boundary, through lookup and listing as well as construction.

## WTC-009 - Maintenance recursively deletes directories matching generated file names

Reported from: worktree-clean.

**High, automatic deletion on unrelated commands.** `reference/clean.md` bases maintenance on leftovers the writer can construct. `docs/commands/clean.md` identifies the nextest entries as private config files. `GeneratedEngineConfig::write` in `src/check_cmd/nextest_lane/engine_config.rs` exclusively creates a file and skips an occupied name.

In `src/maintenance.rs::scan_in`, the project-state matcher ignores file type for nextest names. The callback hands any matching entry to `run`, which chooses recursive removal whenever the observed type is a directory. A directory such as `.brokkr/nextest-synth.123-0.toml/` with contents can therefore disappear on the next ordinary locked command. No nextest write could have left it. The preview also counts it. `scan_artifacts` has the same issue for staging copy names.

Give each enumerator responsibility for specifying the allowed entry type and removal operation. A file-only writer should never nominate a recursive deletion. Test populated directories alongside actual regular leftovers of both kinds, including the lockless preview.

## WTC-010 - Maintenance ignores a stop between removals and loses removal failures

Reported from: worktree-clean.

**Medium.** `docs/commands/clean.md` says an interrupt stops before the next removal and a failed removal contributes to an error exit. The normal cleaner, isolated-target loop and worktree purge have explicit stop checks. The earlier maintenance pass does not.

In `src/maintenance.rs::run` the visitor starts another mutation for each candidate without checking shutdown. Neither `Mutation::claim` nor its file and directory removal methods perform that check. A stop during one large removal therefore permits further removals before dispatch reaches the cleaner. Separately, an ordinary deletion error only emits a warning. It sets neither `kept` nor a scan error and contributes no failure count. With one failed unlink, no successful removals and otherwise complete scans, the function returns false. Dispatch passes that to `cmd_clean`, which can print `nothing to clean` and succeed.

Return a maintenance outcome carrying interruptions, failed removals and reported activity separately. Check for stop before each new removal. Preserve best-effort recovery on other commands while feeding explicit clean's failure summary. Test an injected stop after the first candidate and an unlink failure after successful enumeration.

## WTC-011 - Removing a symlink within a configured directory changes the protected input

Reported from: worktree-clean.

**Medium.** `docs/commands/clean.md` protects candidates inside a configured directory. `docs/brokkr.toml.datasets.md` defines a legacy directory pin to include symlink target text. This makes the link itself input data when it is a member of the directory.

`src/clean/inputs.rs::Inputs::sparing` returns immediately for every symlink candidate, before testing even its parent. For example, configure a plain directory input equal to scratch with a symlink named `bench-sort-output.osm.pbf` inside it. The pbfhogg file sweep accepts that entry and unlinks it. The target survives, but the next legacy digest of the input changes. This differs from cutting an incidental route to a separately configured endpoint, which the docs explicitly allow.

For leaf links check the containing directory's identity and ancestors against directory inputs before exempting the endpoint. Retain the existing test for removing an alias to a separately protected directory. Add a test for an alias that is itself inside a protected directory, including an alternate spelling of its parent.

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
