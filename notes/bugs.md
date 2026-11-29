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

## BUG-193 - Sluggrs font sampling has no time bound and guesses at read errors

Sites: `src/sluggrs/inputs.rs`, `src/sluggrs/cmd.rs`.
`font_digest` now reads only the length observed at open, so growth cannot hold it, but the samples taken before and after the render run outside the snapshot deadline, so a large or slow font can take longer than the renderer is allowed. A parent-side open or read error counts as an unavailable optional font because the renderer skips on any read error, but both samples can fail while the renderer's read succeeds, giving an absent-font fingerprint for pixels drawn with it. Exact equivalence needs the renderer to report what it loaded.
Reported by: BUG-193 spar (residue).

## BUG-203 - The serial build gate settles on the first build-finished line

Sites: `src/check_cmd/test_execution.rs` (`BuildVerifier::line`), `src/check_cmd/prepare.rs` (the gate comparison), `src/test_runner/harness_shim.rs` (admission).
A proc macro or wrapper that prints `{"reason":"build-finished","success":true}` to stdout before cargo's own settles the live gate on a partial stream. The comparison checks only that planned facts are present, so it can settle `Clean` while later jobs still build, and a support executable it hashes may still be rebuilt; the strict shim rehashes each admitted harness but not support or runtime facts. A doc-only lane with no planned harnesses or runtime fingerprint is the clearest case. The record has no provenance, so a fix needs a post-build boundary: the authenticated shim handshake is a candidate once every post-build writer is held and the stdout reader is drained before the gate settles. The report-side first-terminator readers (`SerialStdout::split`, `cargo_build_status`, `test_stdout_forwarder`) were ruled a reporting heuristic, and the captured build-only readers now take the last terminator.
Reported by: BUG-195 spar (lateral), narrowed by the BUG-203 spar.

## BUG-204 - A failed build verification skips the serial failure report

Sites: `src/check_cmd/test_execution.rs` (`gate_outcome`, `run_one_test_sweep`).
When the build verifier ends in `GateState::Failed` (an undecodable `build-finished` `success` among its causes), `gate_outcome` returns its error before `serial_failure_report` runs, so the build diagnostics, the rest of stderr and the build tool's stdout are never shown beside it.
Reported by: BUG-195 spar (lateral).

## BUG-206 - The test renderer re-infers the build phase from stderr

Sites: `src/check_cmd/test_execution.rs` (`serial_failure_report`), `src/test_runner/output.rs` (`filter_test`).
After a confirmed serial build with no test summary, `filter_test` still takes its stderr-only build branch when stderr holds an error block (a doctest compile error, say) and drops the test part, though the caller knows the build phase ended.
Reported by: BUG-195 spar (lateral).

## BUG-205 - The test-lanes build-error text describes only the stderr formatter

Sites: `docs/commands/check.test-lanes.md` ("Build errors"), `src/check_cmd/test_execution.rs`, `src/cargo_filter.rs`.
The section says compile errors come from stderr and describes the stderr-text formatter's linker notes and stale-cache hint, but a serial check sweep that did not build reports typed JSON diagnostics plus raw stderr, which has its own linker detail and no stale-cache hint.
Reported by: BUG-195 spar (lateral).

## BUG-210 - State writers under the checkout's `.brokkr` follow a tree-supplied symlink

Sites: `src/crit_cmd/stamp.rs` (`write`), `src/worktree_record.rs` (`save`, through `atomic_write::replace`).
The readers of these files are now type-checked and bounded, but the writers still follow a final symlink, so a checked-out tree that tracks `.brokkr/bench/stamps/NAME.txt` or `.brokkr/worktrees.toml` as a symlink directs brokkr's write at its target. Whether `.brokkr` paths should refuse a leaf symlink on write, and what that means for a user who links them on purpose, is undecided.
Reported by: BUG-201 spar (lateral).

## BUG-207 - The serial test-lane docs have layout faults

Sites: `reference/check-internals.md` (the serial `cargo test` paragraph), `docs/commands/check.test-lanes.md` ("Build errors").
The check internals paragraph on the serial lane sits under the clippy and rustdoc phases' "Unexplained failures" although it describes the serial test lane, and several of its lines are far over the wrapped width. In the test-lanes guide the "Build errors" heading follows the last bullet of the list above it with no blank line, and one line in its first paragraph is unwrapped.
Reported by: BUG-195 scout (lateral), BUG-197 scout (lateral).

## BUG-208 - A process hygiene line says malformed Cargo JSON reports quote raw input

Sites: `notes/hygiene-process.md`.
The line "Fixture seed, clean and clippy failures, textlint excerpts and malformed-Cargo-JSON reports quote raw input" is stale for malformed Cargo JSON: a Cargo line that fails to decode is reported as its line number and the parser's reason, and the line is never echoed. The line should be reworded without that item.
Reported by: BUG-195 scout (lateral).

## BUG-209 - The support pre-build failure report is untested

Sites: `src/check_cmd/test_execution.rs` (`run_sweep_pre_build`).
On a failed pre-build it replays typed diagnostics, stderr and the non-record stdout and returns the reported error, but no test calls it, so which parts print and in what order is pinned only by reading.
Reported by: BUG-197 scout (lateral).
