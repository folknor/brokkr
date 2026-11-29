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

## BUG-222 - The visual stores' SQLite open follows a linked database file

Sites: `src/visual/db.rs` (`open_writable`), `src/db/store.rs` (`open_read_write`).
The state directory chain is now vetted, but `Connection::open` resolves a symlink at `litehtml-visual.db` or `sluggrs-visual.db` and writes the target, and its WAL and SHM files land beside the target. `SQLITE_OPEN_NOFOLLOW` refuses links in the whole supplied path, so a fix opens a vetted parent and keeps the basename, and checks the journal, WAL and SHM behaviour of the bundled VFS.
Reported by: BUG-216 spar (lateral).

## BUG-223 - A serve generation's log is reopened through a final symlink

Sites: `src/serve/log.rs` (`RetainedLog::open`), `src/serve/supervisor.rs`.
The launcher creates `log` exclusively, but `RetainedLog::open` reopens it in append mode by path, following a link that replaced it. The supervisor already pins the generation directory: pass the original fd, or reopen with `O_NOFOLLOW` and check for a regular file.
Reported by: BUG-216 spar (lateral).

## BUG-224 - The litehtml prepare cache touches a linked entry on a hit

Sites: `scripts/litehtml-prepare/prepare.js` (the cache-hit `utimesSync`).
`.brokkr/prepare-cache` is now a vetted real directory, but a cache hit calls `utimesSync` on the entry by path, which follows a symlink the tree put there. It should `lstat` first and treat a link as a miss.
Reported by: BUG-216 spar (lateral).

## BUG-211 - A queue hygiene line says waiter records are read to EOF

Sites: `notes/hygiene-process.md` (the queue order and liveness entry).
The line "Scans are unbounded and records are read to EOF" is stale for records: the queue opens a waiter record as a regular file and reads it through its descriptor up to a fixed cap (`read_record` in `src/lock/queue.rs`), and `reference/check-internals.md` says so. The line should drop the records clause or name the cap.
Reported by: BUG-201 scout (lateral).

## BUG-217 - A clippy allow sits on a struct that triggers none of its lints

Sites: `src/test_cmd/plan.rs` (`NoMatchNote`).
`#[allow(clippy::too_many_arguments, clippy::too_many_lines, clippy::cognitive_complexity)]` is attached to `NoMatchNote`, a two-field struct, apparently left behind when a function moved. If the function it was meant for still needs it, the allow belongs there; otherwise it goes.
Reported by: BUG-215 scout (lateral).

## BUG-218 - The doc-only BUILD FAILED report is untested

Sites: `src/test_cmd/verdict.rs` (`report_build_failure`, its call in `run_one`).
The doc-only `cargo test --doc` run's build failure prints the filtered stderr on first sighting, then the BUILD FAILED line, then flushes stdout, but no test calls it. It was left out of the captured builds' report value because its first-sighting decision also drives the sink flush before it and its stdout is forwarded live, so a value for it has to model that lifecycle.
Reported by: BUG-215 spar (lateral).

## BUG-219 - The shortfall excerpt strips a direct launch's own Running line

Sites: `src/test_runner/output.rs` (`harness_failure_excerpt`, called from the all-passed-but-harness-failed and unattributed-shortfall branches of `render_test`).
The excerpt drops every line starting `Running ` as cargo progress chatter. The serial lane no longer reaches it for a cargo-reported failure (`filter_cargo_test` shows the wrappers instead), but the parallel and isolated lanes launch binaries directly, where stderr has no cargo banners and a binary's own `Running ...` line may be the reason. The no-summary branch already replays stderr whole for that reason; these two branches still strip.
Reported by: BUG-212 scout (lateral).

## BUG-220 - The doc-only build failure report keeps a never-skipping empty check

Sites: `src/test_cmd/verdict.rs` (`report_build_failure`).
`if !filtered.is_empty()` guards the filtered stderr, but `format_cargo_build_failure` always returns at least its no-parsed-diagnostic line, so the guard never skips. The captured-build reports dropped the same check; this one stayed with the doc-only path.
Reported by: BUG-215 scout (lateral).

## BUG-221 - A test_cmd module doc line runs together after a rewrap

Sites: `src/test_cmd.rs` (module doc, target selection paragraph).
One `//!` line joins two sentences ("...builds and searches only those. Profile-declared `env` vars *are* propagated, so a") and is far longer than its neighbours.
Reported by: BUG-215 scout (lateral).
