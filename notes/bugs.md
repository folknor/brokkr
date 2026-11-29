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

## BUG-193 - Sluggrs font sampling cannot see what the renderer loaded

Sites: `src/sluggrs/inputs.rs`, `src/sluggrs/cmd.rs`.
The samples now share a cooperative five-minute budget and the renderer's `optional font skipped:` stderr lines veto a contradicting unavailable-font record. Still open: a renderer that skips a font both samples read and prints no line, or reads different bytes than they did, keeps the digest; and one syscall blocked on a hung filesystem is not interrupted. Both need the renderer receipt filed as sluggrs#5; the blocked syscall would otherwise need a supervised sampler process.
Reported by: BUG-193 spar (residue).

## BUG-232 - The regular-file reopen trusts that /proc is procfs

Sites: `src/fs_regular.rs` (`RegularPin::reopen`, `PendingReopen::verify`).
The reopen opens `/proc/self/fd/N` for reading and only afterwards checks the descriptor is the pinned inode, so where `/proc` is not procfs (a container with a substitute directory or mount) the readable open reaches whatever that path resolves to, a FIFO or device included, before the identity check refuses it. A `statfs` check that `/proc/self/fd` is `PROC_SUPER_MAGIC` before the first reopen is the candidate.
Reported by: BUG-231 spar (lateral).

## BUG-203 - The serial build gate settles on the first build-finished line

Sites: `src/check_cmd/test_execution.rs` (`BuildVerifier::line`), `src/check_cmd/prepare.rs` (the gate comparison), `src/test_runner/harness_shim.rs` (admission).
A proc macro or wrapper that prints `{"reason":"build-finished","success":true}` to stdout before cargo's own settles the live gate on a partial stream. The comparison checks only that planned facts are present, so it can settle `Clean` while later jobs still build, and a support executable it hashes may still be rebuilt; the strict shim rehashes each admitted harness but not support or runtime facts. A doc-only lane with no planned harnesses or runtime fingerprint is the clearest case. The record has no provenance, so a fix needs a post-build boundary: the authenticated shim handshake is a candidate once every post-build writer is held and the stdout reader is drained before the gate settles. The report-side first-terminator readers (`SerialStdout::split`, `cargo_build_status`, `test_stdout_forwarder`) were ruled a reporting heuristic, and the captured build-only readers now take the last terminator.
Reported by: BUG-195 spar (lateral), narrowed by the BUG-203 spar.

## BUG-211 - A queue hygiene line says waiter records are read to EOF

Sites: `notes/hygiene-process.md` (the queue order and liveness entry).
The line "Scans are unbounded and records are read to EOF" is stale for records: the queue opens a waiter record as a regular file and reads it through its descriptor up to a fixed cap (`read_record` in `src/lock/queue.rs`), and `reference/check-internals.md` says so. The line should drop the records clause or name the cap.
Reported by: BUG-201 scout (lateral).
