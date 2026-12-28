# Defects in the test runner and brokkr test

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

## TST-022 - A rejected libtest record takes the failed test's output with it

Reported from: work on reporting whole failure messages.

In `src/test_runner/libtest_json.rs`, `JsonReconstructor::observe_bytes`
decodes a record and then asks `StreamOutcome::accept`. When that returns a
protocol issue (a second result for one test, a result with no start, a name
repeated in a later suite of the same binary), it reports `RejectedLibtest`
and returns only the text that preceded the record on the line. The record's
`stdout` and `message` are dropped, so the check says the record was invalid
but not what the test printed. A record that fails to decode is different: its
raw line is passed through.

It takes a harness that breaks libtest's lifecycle, such as a custom harness,
or a test that prints a libtest-shaped failed record.

## TST-023 - The test lanes page says `brokkr test NAME` runs doctests

Reported from: work on doc-only sweeps over packages without a library.

`docs/commands/check.test-lanes.md`, section Doctests, says "`brokkr test NAME`
runs the full `cargo test` default, so a deliberately named doctest still
runs". Outside a doc-only sweep a focused run builds `--tests` and launches the
harnesses directly, so it reaches no doctest, as `docs/commands/test.md`
(Search and execution) says. Every `brokkr test` run without a `doc_only` sweep
shows it. The fix is to say a named doctest runs only in a `doc_only` sweep.
