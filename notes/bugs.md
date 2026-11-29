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

## BUG-193 - Sluggrs font sampling has no time bound and guesses at read errors

Sites: `src/sluggrs/inputs.rs`, `src/sluggrs/cmd.rs`.
`font_digest` now reads only the length observed at open, so growth cannot hold it, but the samples taken before and after the render run outside the snapshot deadline, so a large or slow font can take longer than the renderer is allowed. A parent-side open or read error counts as an unavailable optional font because the renderer skips on any read error, but both samples can fail while the renderer's read succeeds, giving an absent-font fingerprint for pixels drawn with it. Exact equivalence needs the renderer to report what it loaded.
Reported by: BUG-193 spar (residue).

## BUG-202 - A process hygiene entry misdescribes the guard status read

Sites: `notes/hygiene-process.md`, `src/guard.rs`.
The guard-enrolment entry in the process hygiene notes says status "reads one Cargo-home document", but the guard report now reads the Cargo config chain from the current directory, so that entry's premise is partly stale and should be rewritten against the current report.
Reported by: wrapper-selection scout (lateral), confirmed by its implementer.

## BUG-196 - Malformed Cargo records are recognised by one exact prefix

Sites: `src/cargo_json.rs`.
`parse_cargo_json_line` treats a line as a malformed Cargo record only when it starts with `{"reason":` exactly, so a malformed record with the key spaced or reordered is classed as ordinary output and can be replayed.
Reported by: serial stdout split fixer (lateral).

## BUG-197 - The serial failure branch's wiring has no test

Sites: `src/check_cmd/test_execution.rs`, `src/check_cmd/test_execution_tests.rs`.
The report itself is tested through `serial_failure_report`, but nothing runs `run_one_test_sweep`'s failure branch, so the diagnostics it hands the report (from `owned_build_diagnostics` over the build part and stderr) and the verdict-driven lines after it are unexercised.
Reported by: serial stdout split fixer (lateral).

## BUG-203 - The serial stdout split trusts the first build-finished line

Sites: `src/check_cmd/test_execution.rs` (`SerialStdout::split`).
A proc macro or wrapper that prints a well-formed `build-finished` line to stdout before cargo's own cuts the split early, so cargo's later records reach the test renderer as test output, and a spoofed `"success":true` makes the build read as confirmed. Cargo gives no provenance for its records on a shared stream.
Reported by: BUG-195 spar (lateral).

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

## BUG-199 - A digest entry's text still describes a reader that no longer exists

Sites: `notes/hygiene-host.md` (HOST-020), `src/preflight/digest.rs`.
HOST-020 says the stable reader "checks type before opening through a different operation and checks inode only after the read, so a special file can block it". At HEAD `hash_file_stable` and `hash_file` open through `fs_probe::open_regular` (nonblocking, type checked on the descriptor), so that clause no longer holds; the entry's other clauses were not re-verified.
Reported by: BUG-193 scout (lateral).

## BUG-200 - The test output module doc names the wrong diagnostics reader

Sites: `src/test_runner/output.rs`.
The module doc says compiler diagnostics use the shared cargo JSON reader, but `filter_test`'s compile-error branch reads stderr through `rustc_text` and `cargo_filter::filter_test_build_failure`.
Reported by: BUG-190 scout (lateral).

## BUG-201 - A linked checkout's git file is read by name after a separate type check

Sites: `src/worktree.rs` (`legacy_git_dir`).
`symlink_metadata` checks the `.git` entry is a regular file and `std::fs::read` then opens it by name with no size limit, so a replacement between the two (a FIFO, a large file) can block or grow the read. Other by-name unbounded reads from the same unclassified sweep: `src/test_runner/harness_shim.rs`, `src/launch/mod.rs` (the receipt), `src/test_cmd/focused.rs`, `src/serve/registry.rs`, `src/install_step/registry.rs`, `src/worktree_record.rs`, `src/crit_cmd/stamp.rs`, `src/check_cmd/binary_timings.rs`, `src/check_cmd/accounting/journal.rs`, `src/config_parts/user.rs`.
Reported by: BUG-193 scout (lateral).
