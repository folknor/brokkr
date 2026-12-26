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

## CNV-011 - Filtering one Cargo value changes unrelated CRLF values

Reported from: conventions.

**Lower impact.** The `strip_rustflags` documentation explicitly promises byte preservation for a value with no match. `matching::filter_document` serializes the entire `DocumentMut` when any value changes. The locked toml_edit 0.25.22 implementation in `src/raw_string.rs` writes pieces split on carriage returns in both raw encoders.

Use a CRLF config with a matching single-line `build.rustflags` and a separate, unmatched multiline `target.'cfg(unix)'.rustflags` array. The newlines inside the second array become LF in the installed copy. The original is normally restored byte-for-byte. This discrepancy matters during the hold, including to checks that inspect the temporary config. Apply replacements to the matched value spans in the original bytes and verify the other slices unchanged.

## CNV-014 - The promised source nesting limit is not enforced

Reported from: conventions.

The test-code section promises a source nesting limit and the module documentation of `src/test_code/facts.rs` says the graph checks token nesting before parsing. `Sources::analyze` and `facts::analyze` explicitly say the pre-scan was removed after it rejected an ordinary wide match arm. The enforced limits are source bytes, paths, edge visits and analysis bytes. Deeply nested token groups can reach recursive `macro_tokens_in` without any depth check. A selected standalone source also goes through this path even if Cargo never compiles it. Correct the stale promise. If a bounded failure is required, measure actual depth or isolate the parser, preserving the wide-arm case.

## CNV-016 - Gremlin findings use far more memory than the input limit suggests

Reported from: conventions.

Gremlin findings have a much larger memory cost than the input limit suggests. A 128 MiB selected file filled with invalid bytes produces 134,217,728 records. On 64-bit Linux the two fat references and two coordinates alone occupy 48 bytes per record, at least 6 GiB before the codepoint, vector moves in `scope::prioritize` or the single rendered error string. The broad include and byte-wise invalid reporting are both documented. Stream ordered findings or spool them while retaining counts and full evidence. Sharing the path allocation alone cannot bound the report.

## CNV-017 - The docs source-path script reads type definitions out of string literals

Reported from: conventions.

The docs source-path script's `TYPE_DEF` reads raw source, including examples. For instance a Rust string containing `struct DemoWidget;` alone causes a backticked `DemoWidget` in a consumer example to be reported as an internal type. The script acknowledges the heuristic. Its regular expression also accepts a prefix before an underscore in a longer identifier. Feed the script actual declaration names from the existing Rust syntax pass if this gate is to distinguish definitions from examples.

## CNV-018 - splice_graph.py does not do what --prod advertises

Reported from: conventions.

The other repository script `scripts/splice_graph.py` advertises that `--prod` ignores everything from the first test module onward. It actually removes individual brace-delimited module blocks, retains later production references and computes definitions and duplicates before removal. Two included fragments with the same stem in different directories also overwrite each other in `bodies`. This is separate from the active docs gate. The repository's own wiring test now rules out the layout that helper analyzes.

## CNV-019 - Failed rustdoc stamps can go unwarned

Reported from: conventions.

The rustdoc config page says stamp failures warn. In `src/rustdoc_check.rs` a failed target-root open warns only if the output includes an inferred path. For a reported index, `refresh_placeholder` silently ignores open and inspection errors and sends a failed timestamp write only to `console.detail`. A verified placeholder whose mtime cannot be changed therefore produces no console warning. Distinguish an intentionally ineligible rendered page from an attempted stamp that failed.

## CNV-020 - A relative gremlin exclusion can still let the fixer edit that directory

Reported from: config-cli.

`docs/brokkr.toml.conventions.md` says excluded directories are skipped by
both the scan and the rewrite. `[gremlins] exclude = ["./vendor"]` (with the
key on the next line) passes `src/config_parts/gremlins.rs::parse`. It is
relative and contains more than just current-directory components.
`GremlinsConfig::is_excluded` trims trailing slashes and compares path
components directly. Rust preserves a leading `CurDir` component, while
Git reports `vendor/file.rs` without one. Neither equality nor
`starts_with` matches. The shared selection in `src/gremlins.rs` thus
admits a tracked vendored source for `--fix-gremlins`. A built-in
replaceable character in it can be rewritten.

Test `vendor`, `vendor/`, `./vendor` and `vendor-extra` against scan and
rewrite selection. Removing a leading current-directory marker would change
the effective scope of existing rules, so first flag the ineffective
spelling in audit and seek approval for any change of meaning. Do not
collapse parent components through symlinks.

## CNV-021 - An out-of-line module with a conditional path selects both files

Reported from: a fixer working on the inline module case.

For an out-of-line module whose path is switched by `cfg_attr`, the test-code
classifier keeps both the plain path and the conditional one when both can be
active. Under a `test_code = "only"` rule that can select a file the test
build never loads. The inline case was since ruled to follow every candidate
directory on purpose, on the ground that `"only"` covers code some test build
may contain. If that reading holds here too, this entry only owes a comment at
the site saying so.

## CNV-022 - An orphaned repair backup can refuse an unrelated file

Reported from: a reconciler working on the in-place source repair.

Backups in `src/scope/tree/repair.rs` are keyed by inode number. If an editor
replaces a file whose repair was interrupted, the backup stays. An unrelated
file that later reuses the inode number is then refused by `--fix-gremlins`
until the backup is deleted by hand. The error names the original path. Only
`--fix-gremlins` looks for interrupted repairs, so a plain check never says
that one is pending.

## CNV-023 - The adapter group misses a marker above a dotted assignment

Reported from: a reconciler working on the manifest gate.

`[manifest.adapter_group]` cannot see a marker comment or a blank line directly
above a dotted assignment such as `foo.workspace = true`, because
`dependency_groups` in `src/manifest.rs` reads the wrong decoration there for
the adapter lookup. The sort check now reads the leading whitespace from the
final key component. Reading the marker the same way could change what an
existing config matches, so establish whether any project would be affected
before changing it, and document the limit if it stays.
