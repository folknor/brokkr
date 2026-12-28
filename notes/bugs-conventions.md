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

These were found by reading the source while other work was done. The examples
are cases derived from the code, not observed failures.

## CNV-025 - A textlint selection can pass over a file whose gremlin repair was cut short

Reported from: work on loading a config through its unfinished repair.

`brokkr check --textlint NAME` runs no repair, neither in the early pass
(`judge_selection` in `src/check_cmd/preflight.rs`) nor under the lock
(`cmd_check_selected`). A file whose repair was interrupted holds a marker
that starts with a NUL byte. If that byte falls inside textlint's binary probe
(the first 8,000 bytes), the rule skips the file as binary and the selection
prints a pass although the file has a violation. In a longer file the rule
scans a mixture of the two versions instead. `unsettled` asks
`owes_recovery` only for the Cargo config names.

It takes a brokkr that died in the middle of a repair of a file the rule
selects, and then a selection before the next full `brokkr check`. A torn
`brokkr.toml` used to stop the command before the scan and no longer does. The
fix needs a decision: treat the scan as incomplete when a selected input owes
recovery, or scan the saved original.
