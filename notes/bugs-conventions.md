# Defects in the convention gates and source rewriting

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

## CNV-001 - Gremlin repair can strand the checkout with flags removed

Reported from: conventions.

**High.** The restoration contract in `docs/brokkr.toml.md` under `strip_rustflags` and the repair contract in `docs/brokkr.toml.conventions.md` under gremlins conflict in one ordinary invocation. No other writer or interruption is needed.

Take a tracked `.cargo/config.toml` with a comment containing U+2019, a `[build]` table and `rustflags = ["-Copt-level=2"]`. Configure `strip_rustflags = ["-Copt-level=2"]` and run a check with `--fix-gremlins`.

1. Lock acquisition activates `HeldTree` in `src/tree_policy.rs`. The strip transaction moves the original to `config.toml.brokkr-original` and installs a marked copy with an empty flag array. Its marker includes the hash of the filtered body, comment included.
2. The check loads `TreeSnapshot` inside that hold. `git::visible_paths` lists the live name. The original's final extension is now `brokkr-original`, outside the default scan. Git's special cleanliness accounting in `src/git/tree_state.rs` does not redirect convention reads.
3. `gremlins::fix` repairs the comment in the installed copy. The next scan reads the repaired bytes and can pass. The marker still describes the previous body.
4. `Installed::drop` in `src/cargo_config_strip/transaction.rs` calls `recover_name`. With both files present, `restore_installed` requires `installed_over` to verify the marker. It fails. Drop warns, leaving the edited filtered config live and the uncorrected original beside it. The next locked operation encounters the same conflict. The operator must merge the repair back into the original to preserve both intentions.

This extends beyond the fixer. A textlint rule forbidding the stripped token in the tracked file can pass, and `disable_toolchain` makes a tracked `rust-toolchain.toml` appear absent to header, gremlins and textlint. An audit of the unedited files can see selectors the run then loses. A broad include can even select reserved sidecars.

Separate the checkout used as convention input from the temporary Cargo view. Plan repairs against the original names under the hold, before publishing derived files, and regenerate derived files from the repaired input. Keep recovery's refusal to discard a changed copy. Test both policies with an assertion on the final file bytes, sidecars and a second lock acquisition, in addition to the gate result.
