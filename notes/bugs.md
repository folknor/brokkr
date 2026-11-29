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

## BUG-212 - A failed doctest disappears behind an earlier named test failure

Sites: `src/test_runner/output.rs` (`filter_test`'s roster branch, `format_test_failures`).
With `--no-fail-fast`, a suite can report a fully attributed failure and rustdoc can then fail before printing its own summary. The roster branch keeps stderr only for an attribution shortfall and names only signal crashes, so cargo's `error: doctest failed` wrapper and rustdoc's diagnostics are dropped from the report.
Reported by: BUG-206 spar (lateral).

## BUG-216 - Writers under the checkout's `.brokkr` follow a symlinked directory

Sites: `src/main_parts/dispatch.rs` (`init_project_state`), `src/atomic_write.rs` (`open_dir`), every `.brokkr` writer's `create_dir_all`, `src/crit_cmd/mod.rs` (`CRITERION_HOME` for the child).
The crit stamp and `worktrees.toml` writers no longer follow a final symlink (the hash cache still does, through `atomic_write::replace`), but every writer resolves its parent directories by name, so a checked-out tree that tracks `.brokkr` itself or a directory inside it (`.brokkr/bench`, `.brokkr/bench/stamps`) as a symlink still sends the write outside the checkout. Setup only warns about a symlinked `.brokkr`. Containment needs the directory chain walked without following links, for all writers at once, and criterion's own writes under `CRITERION_HOME` are outside brokkr's opens altogether.
Reported by: BUG-210 spar (lateral).

## BUG-213 - Removing a manifest lint from stderr also removes the lines after it

Sites: `src/check_cmd/diagnostics.rs` (`stderr_without_manifest_lints`), `src/rustc_text.rs` (`rustc_blocks`).
`rustc_blocks` attaches every line after a column-zero `warning`/`error` header to that block until the next such header, so a cargo progress line or build-script print that follows a manifest lint joins the lint's block and is dropped with it from the replayed stderr of a failed serial build or support pre-build. The removal needs to know where a manifest lint's own lines end (its `-->`, gutter, `=` note and `help:` lines). The pre-build failure tests keep the lint directly before the next header so they do not pin the swallow.
Reported by: BUG-209 spar (lateral).

## BUG-214 - Build diagnostic dedup can keep a hidden dependency copy over a member's

Sites: `src/check_cmd/diagnostics.rs` (`owned_build_diagnostics`), `src/diagnostic.rs` (`key_as`).
Dedup runs before the dependency-warning filter, and `DiagnosticKey` holds level, code, site and message but no package or owner. A site-less warning a dependency emits first and a workspace member emits second with the same text collapses to the dependency copy, which `render_build_diagnostics` then hides, so the member's warning never shows.
Reported by: BUG-209 spar (lateral).

## BUG-211 - A queue hygiene line says waiter records are read to EOF

Sites: `notes/hygiene-process.md` (the queue order and liveness entry).
The line "Scans are unbounded and records are read to EOF" is stale for records: the queue opens a waiter record as a regular file and reads it through its descriptor up to a fixed cap (`read_record` in `src/lock/queue.rs`), and `reference/check-internals.md` says so. The line should drop the records clause or name the cap.
Reported by: BUG-201 scout (lateral).

## BUG-215 - The `brokkr test` pre-build failure report is untested

Sites: `src/test_cmd/plan.rs` (`run_pre_build`'s failure branch, `report_tool_stdout`, and the harness build's BUILD FAILED branch).
On a failed build `brokkr test` prints the stderr-formatted build errors, replays the non-record stdout and then the BUILD FAILED line, but no test reaches these branches, so which parts print and in what order is pinned only by reading. The check support pre-build's report was made a value and tested; this form reads stderr text instead of typed diagnostics and has no equivalent seam.
Reported by: BUG-209 scout (lateral).
