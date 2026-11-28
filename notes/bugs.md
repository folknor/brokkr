# Bugs

Defects turned up by the hygiene hunt. Each entry says what the hunter traced; none has been verified.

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

## Check and test

## Convention gates

## Cargo integration and launch

## Lock, process and reservations

## Host and output

## Bench, stores and results

## Worktree, deps and crit

## Visual projects and datasets

## BUG-198 - The uncertain-run hint says a lookup shows whether it landed

Sites: `src/bench/publication.rs`, `docs/commands/bench.md`.
`Subject::run` tells the operator `brokkr results UUID` "shows whether it landed", and the bench guide repeats it, but a lookup can find different content under the uuid (a final conflict) or run before an outstanding write commits, so it does not settle the question by itself.
Reported by: unknown-outcome diagnostic spar (lateral).

## BUG-192 - A large dirty listing fails capture before the dirty refusal

Sites: `src/worktree.rs`, `src/git/tree_state.rs`.
Worktree admission reads Git status through the capped capture before either inventory, so a big enough dirty listing fails on the cap instead of reaching the usual dirty-tree refusal.
Reported by: wave 15 fixer (lateral).

## BUG-193 - More readers still open by name or read past their size check

Sites: `src/test_runner/plan.rs`, `src/launch/probed.rs`, `src/litehtml/cmd.rs`, `src/litehtml/reference.rs`, `src/visual/compare.rs`, `src/sluggrs/inputs.rs`.
`FileHash::read` and `load_env` open by name with no regular-file check, so a FIFO swapped in stops focused test preparation or a saved serve environment read. `write_cached_file` reads its cache file with a blocking open. `read_meta` checks for a regular file but sets no size budget for the sidecar. `decode_png_reader` checks the encoded size before decoding, so a PNG growing in place can exceed it, and `font_digest` can read a growing font past the renderer's wall limit.
Reported by: wave 18 fixers (lateral).

## BUG-194 - A permissive shim runs its program when the verdict never arrives

Sites: `src/test_runner/harness_shim.rs`.
A closing session answers REFUSE in either mode, but a permissive `run_shim` treats any transport failure (EOF, a failed nonblocking `send_verdict`, a connect after the acceptor dropped the listener in teardown) as leave to exec unisolated. A direct cargo child can then still run unverified, ahead of a build-gate expiry record or during a stop, when the refusal is lost in transit. Closing it needs a shim-side policy for direct children that does not fall back on a missing verdict, which changes the deliberate permissive fallback for isolation failures.
Reported by: build-gate expiry spar (lateral).

## BUG-195 - A serial build failure with no test summary drops build-side stdout

Sites: `src/check_cmd/test_execution.rs`.
When a failed serial `cargo test` run has a build error and no test summary, only the build diagnostics and stderr are printed, so non-record stdout a build tool printed before `build-finished` is lost.
Reported by: serial stdout split fixer (lateral).

## BUG-196 - Malformed Cargo records are recognised by one exact prefix

Sites: `src/cargo_json.rs`.
`parse_cargo_json_line` treats a line as a malformed Cargo record only when it starts with `{"reason":` exactly, so a malformed record with the key spaced or reordered is classed as ordinary output and can be replayed.
Reported by: serial stdout split fixer (lateral).

## BUG-197 - The serial failure dispatch has no test

Sites: `src/check_cmd/test_execution.rs`, `src/check_cmd/test_execution_tests.rs`.
The `SerialStdout` split is tested, but the failure-branch dispatch that routes its two sides to the build diagnostics and the test renderer is not.
Reported by: serial stdout split fixer (lateral).
