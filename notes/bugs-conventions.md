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

## CNV-002 - A failed repair can erase an untracked source file

Reported from: conventions.

**High.** `TreeSnapshot::write_edit` in `src/scope/tree.rs` checks the descriptors carefully, evicts the cached copy, calls `set_len(0)`, then calls `write_all`. The original bytes have no recovery path. An I/O error after truncation leaves a zero-length file or a prefix. A watchdog exit in the same interval has the same effect. All hard links see the damage. Untracked files are explicitly covered by the fixer and may have no other copy.

For example, use a selected untracked Markdown file with one fixable character and inject an error on the first write after a successful truncate. `gremlins::fix` only appends a `FixSummary` on success. The phase reports a rewrite error and any earlier successes, with no indication that this failing file has lost its contents. A later scan of the empty file can be clean.

The reference explicitly wants in-place writes for shared inodes. Preserve a recoverable preimage through the destructive interval for those writes, with rollback on ordinary errors and recovery on restart. A staged replacement is simpler for unshared regular targets where the directory permits it. Exercise short write followed by failure, death after truncation, hard links and a symlink to a target outside the checkout.

## CNV-003 - A concurrent edit can be certified using bytes that never matched the saved stamp

Reported from: conventions.

**High.** The snapshot contract in `reference/check-internals.md` under Convention inputs says the shared stamp and bytes describe the repaired file and a successful shortened check verifies them. `write_edit` obtains the final stamp from the descriptor but supplies the bytes from its own output buffer to `remember`. There is no check that those bytes are what the new stamp describes.

A concrete interleaving on a small tracked Markdown file is enough. Let brokkr finish `write_all`. Before its `target.metadata()`, let a second writer overwrite the same inode with different Markdown containing a fresh violation and close it. Brokkr adopts the second writer's stamp, clears the digest, then caches its own clean buffer. `read` returns that buffer on a cache hit. `verify_prose` sees the same path, the second writer's stamp, the same inventory and Markdown-only dirt. The violation is still on disk at verification. This is a persistent change, beyond the reference's caveat about transient edits between observations. A writer between the final pre-write check and truncation can also lose its edit.

Verify the resulting bytes on the pinned inode with stable before/after stamps, compare them with the intended output and recheck the selected name before committing the observation. The already open read descriptor can be used with positional reads. On disagreement fail the repair and invalidate the observation. Keep the separate limit on what can be promised about racing writers explicit. Test with a synchronization point between write and metadata, including equal-length replacement bytes.

## CNV-004 - Raw Rust identifiers defeat the fixture's unconditional inclusion proof

Reported from: conventions.

**High.** The fixture inventory in `docs/brokkr.toml.conventions.md` says every listed file must compile through unconditional module declarations and every route with `cfg` or `cfg_attr` is refused. In `src/check_cmd/fixture_lint/walk.rs`, `is_conditional` uses `Path::is_ident`, `path_attr` does the same, and module names come from `m.ident.to_string()`. The pinned syn 3.0.10 delegates the comparison to the identifier. In proc-macro2 1.0.107's fallback implementation a raw identifier only compares equal to a string with its `r#` prefix. Rust resolves the underlying identifier, as `src/test_code/cfg.rs::is_named` already accounts for.

Put this in a fixture library beside an ordinary call that produces an expected warning:

```rust
#[r#cfg(any())]
mod clean;
```

List `src/clean.rs` as clean. The walker reads it and credits reachability. Rust removes the declaration. The required warning elsewhere and the fresh library artifact can both exist, so the variant can pass without compiling the clean file. A raw `cfg_attr` can do the same. Conversely, `mod r#type;` sends the walker looking for `r#type.rs` instead of `type.rs`.

Share identifier normalization and path spelling between both Rust walkers while keeping their different proof policies. Cover raw inner attributes, module names and path attributes. The repository's own `src/fmt_cmd.rs` wiring test has the same comparison problem. `spelled_includes` misses `r#include!("fragment.rs")` and the alias test misses raw `cfg` and `path`.

## CNV-005 - Test-only inline module path switches silently route lint to the wrong file

Reported from: conventions.

**High for test-only rules.** The textlint contract promises to follow module paths under `cfg_attr`, and specifically refuses an inline module with such a path in production. Consider this crate root:

```rust
#[cfg(test)]
#[cfg_attr(test, path = "alternate")]
mod outer {
    mod leaf;
}
```

Put an unconditional forbidden call inside a function in `src/alternate/leaf.rs`. Select it with a `test_code = "only"` rule. In the test build the inline module's lookup directory is `src/alternate`. No other target reaches the file.

In `src/test_code/facts.rs`, `Collector::module` enters `attributed` first, which sets `self.test`. The conditional path triggers `refuse`, which immediately returns in that context. The inline branch proceeds with the ordinary directory `src/outer` and never follows the alternative. `Walk::follow` accepts the absence of both ordinary candidates. In `graph.rs::verdicts` the actual file falls back to standalone classification. It has no local cfg mask, so the only rule sees no bytes. A leftover `src/outer/leaf.rs` would receive test-only status instead, even though that build doesn't load it.

Resolve the known test branch before visiting children, or carry an unresolved test selection through to the affected rules. Test both directories with distinct tokens and compare against test-build depfiles, extending the existing differential fixtures. A production-only refusal cannot serve as a test-selection decision.

## CNV-006 - Manifest sorting drops entire classes of declarations

Reported from: conventions.

**Medium.** `docs/commands/check.md` describes full dependency sections as their own sorting group, and the conventions table requires alphabetical dependency keys within blank-line groups. `check_sorted_table` in `src/manifest.rs` calls `dependency_groups(table, false)`. That function skips every `Item::Table` before considering whether it is dotted. Both examples below pass the ordering loop with zero keys:

```toml
[dependencies]
zebra.workspace = true
alpha.workspace = true
```

```toml
[dependencies.zebra]
version = "1"
[dependencies.alpha]
version = "1"
```

The first form is especially relevant in a workspace. Dotted assignments can also sit between ordinary values, where dropping the key drops its leading blank-line boundary too. The existing test for a full section following inline declarations only establishes that those two sequences are independent.

Retain dotted assignments in their physical group and give explicit section headers a separate ordered sequence. Check inversions within each, mixed forms and resets across blank lines. Preserve the existing exemption across the two sequences.

## CNV-007 - The TOML section gate reads data as headers

Reported from: conventions.

**Medium.** `in_toml_section` promises to use the last section header. `FileText::new` in `src/textlint/matcher.rs` calls `toml_section(line.trim())` independently on every physical line. The helper recognizes quotes within a candidate header but carries no state from earlier lines.

```toml
[package]
description = """
[dependencies]
"""
forbidden = true
```

A rule for `package` misses the last line and a rule for `dependencies` can flag it. There is only one table. Likewise a nested array element on its own line can look like a header. The incorrect state lasts until another recognized header. Preserve the textual key spelling and partial-snippet support while tracking multiline strings and unfinished values. Test both directions, including a literal multiline string.

## CNV-008 - The table_row_only filter is a pipe-prefix test

Reported from: conventions.

The adjacent `table_row_only` filter is simply `trim_start().starts_with('|')`. It accepts a line of a fenced shell example beginning with a pipe and misses data rows such as `a | forbidden` under a Markdown table header and delimiter with optional outer pipes. The documentation promises Markdown table rows. Align the predicate and the stated scope, accounting for existing users of the prefix behavior.

## CNV-009 - A bad dependency selector conceals other audit findings

Reported from: conventions.

**Medium.** The audit section of `docs/commands/check.md` explicitly lists every invalid name, dead glob, invalid exception and root outside its sweep. In `src/dependency_rules.rs`, `WorkspacePackages::resolve` collects selector errors but throws away the valid candidates whenever there is any error. `resolve_scoped` uses `?` before comparing candidates with the sweep. `selector_findings` consequently cannot emit both categories for one rule.

In a workspace with `app` and `db`, use a sweep selecting only `app` and a rule with `from = ["db", "missing"]`, that sweep and a forbidden package. Audit reports the missing name. The independent finding that `db` is outside the sweep appears only after the first correction. The same happens with a dead `from_paths` sibling.

Return the resolved subset and diagnostics together, apply valid exclusions, check the remaining known roots, then let the phase refuse invalid jobs and the audit print all errors. Combine the existing outside-sweep and mixed-invalid-selector tests.

## CNV-010 - One malformed manifest can erase the promised per-file report

Reported from: conventions.

**Medium.** The manifest contract says a parse failure yields one `unparseable` violation and allows other manifests to be judged. `scan_report` accumulates that finding locally, then uses `?` on both `check_document` and `check_adapter_group`. Either can discard the whole vector.

For example, enable an adapter group, keep its marked workspace root valid, and introduce a TOML syntax error in the only manifest declaring a package in `forbidden_in`. The package disappears from `manifests`. The subsequent name validation returns a config error saying no scanned manifest declares it. The operator gets neither the file's parse error nor any sort violations already found elsewhere. A malformed selected workspace root plus a member inheriting an aligned dependency likewise becomes a missing-workspace error in `resolved_dep_version`.

Keep file findings and incomplete cross-file checks in one report, following the textlint phase's treatment of classifier failures. A failed parse is insufficient evidence that a package or marker was removed. Test that both the malformed file and an independent finding survive.

## CNV-011 - Filtering one Cargo value changes unrelated CRLF values

Reported from: conventions.

**Lower impact.** The `strip_rustflags` documentation explicitly promises byte preservation for a value with no match. `matching::filter_document` serializes the entire `DocumentMut` when any value changes. The locked toml_edit 0.25.22 implementation in `src/raw_string.rs` writes pieces split on carriage returns in both raw encoders.

Use a CRLF config with a matching single-line `build.rustflags` and a separate, unmatched multiline `target.'cfg(unix)'.rustflags` array. The newlines inside the second array become LF in the installed copy. The original is normally restored byte-for-byte. This discrepancy matters during the hold, including to checks that inspect the temporary config. Apply replacements to the matched value spans in the original bytes and verify the other slices unchanged.

## CNV-012 - Script diagnostics suppress some error blocks

Reported from: conventions.

**Lower impact.** The script diagnostics table promises every column-zero error block and a count of suppressed warnings. `append_script_failure` and `append_rustc_errors` in `src/check_cmd/conventions.rs` filter again by `BlockKind::Finding`. With a failing sentinel and these three lines on one stream:

```text
error: first failure
error: could not compile helper because the input file was missing
  additional context from the script
```

The first error selects the rustc view. `src/rustc_text.rs::is_failure_summary` drops the second block and its context solely on the prefix `could not compile `. A lone second block would instead get the opaque fallback. Warning tallies and status blocks are excluded from the count too. Either preserve all declared blocks for this view or specify the extra filtering. Compiler accounting has a different reason to discard summaries.

## CNV-013 - Script-check notes retain terminal escape payloads

Reported from: conventions.

Separately, `src/script_check.rs::render_note` removes CSI sequences but consumes only the introducer for other escape families. A note carrying an OSC 8 hyperlink (ESC, `]8;;https://example.org`, BEL, visible label, closing OSC) prints the control payload including the URL and delimiters as text. That can displace the actual disclosure beyond the 240-character cut. The note contract says terminal escapes are stripped. Test OSC terminated by BEL and by ESC plus backslash, alongside the existing CSI cases.

## CNV-014 - The promised source nesting limit is not enforced

Reported from: conventions.

The test-code section promises a source nesting limit and the module documentation of `src/test_code/facts.rs` says the graph checks token nesting before parsing. `Sources::analyze` and `facts::analyze` explicitly say the pre-scan was removed after it rejected an ordinary wide match arm. The enforced limits are source bytes, paths, edge visits and analysis bytes. Deeply nested token groups can reach recursive `macro_tokens_in` without any depth check. A selected standalone source also goes through this path even if Cargo never compiles it. Correct the stale promise. If a bounded failure is required, measure actual depth or isolate the parser, preserving the wide-arm case.

## CNV-015 - Multiline textlint excerpts trim the whole line once per match

Reported from: conventions.

`span_excerpt` in `src/textlint/matcher.rs` caps copied characters, but it trims the entire line anew for each reported multiline match. A line with 3 MiB of leading spaces and 20,000 consecutive `x` characters, matched by multiline `x`, stays under both source and finding limits. It induces about 59 GiB of repeated whitespace inspection. The one-second repeat-search clock deliberately excludes reporting. Cache trim offsets once per physical line and reuse them when producing excerpts. The source and regex limits alone do not bound this cost.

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
