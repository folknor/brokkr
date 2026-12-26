# Defects in durable state and filesystem primitives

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

## STO-010 - The trim parser credits noncanonical success lines

Reported from: storage-fs.

`src/fstrim.rs` describes `parse` as requiring each complete line in its exact form and stopping at the first malformed line. The version parser even rejects a leading plus and redundant zeroes. In `src/fstrim_wire.rs`, stage numbers use ordinary Rust integer parsing. After the valid header, lock and target lines from the existing test fixture, the following body with a final newline and exit 0 passes `Trim::completed`.

```text
sync ok +1
trim ok 0002 +3
```

The helper's formatter cannot emit those spellings. Device components also accept redundant zeroes. A different version header still allows stage credit, although the version check in `completed` prevents overall success. `to_reset` omits the protocol, so that particular explanation for incomplete status disappears from the stored record.

Use canonical decimal decoding for live fields and stop crediting stages at a mismatched version. Keep the historical reset decoder separate as the existing compatibility tests require. These are parser-only cases. I found no normal helper emission of those malformed lines.

## STO-011 - History help overstates recording coverage

Reported from: storage-fs.

The long help in `src/cli/schema.rs` and module description in `src/history.rs` say every invocation is recorded. `run_cli` in `src/main_parts/bootstrap.rs` deliberately excludes history itself, check history, check audit, clean dry runs, bare lock, kill and bare guard. Early exits such as version output also bypass recording. A successful history lookup followed by another lookup therefore never shows the first one. The recovery and inspection exclusions have explicit reasons. Describe the best-effort coverage and exclusions in help and keep those commands independent of recording.

## STO-013 - Civil dates render negative years with a short width

Reported from: storage-fs.

`CivilDate::iso` promises ISO YYYY-MM-DD and accepts negative years. The signed width in `Display` includes the sign, so year -1 renders as `-001` before the month. The arithmetic tests cover negative years but only round-trip day counts. Define the supported display range or format a separate sign and padded magnitude. I found no ordinary current-date failure from this discrepancy.
