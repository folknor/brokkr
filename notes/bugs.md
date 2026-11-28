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

## BUG-103 - Process scans can miss churning or out-of-view carriers

Sites: `src/process/table.rs`, `src/serve/carriers.rs`, `src/stray.rs`.
The snapshot now records failures and serve and the orphan reaper refuse on partial evidence. Other snapshot consumers stay best-effort (the stray reaper skips the completeness check), and process churn or carriers outside serve's visibility contract can still escape a scan.
Reported by: wave 1 fixer (lateral).

## Convention gates

## Cargo integration and launch

## BUG-037 - Some data and notice writes stay best-effort

Sites: `src/output/console.rs`, `src/main_parts/bootstrap.rs`.
Build, passthrough, history and results output now propagate write errors, and a failed run log closes and warns once. `--version` and `install --names` still use the best-effort writer and warn without changing exit status, and operator notices such as empty-result messages stay best-effort.
Reported by: launch-and-install, results-server-and-stores, config-cli-startup, host-fs-output.

## Lock, process and reservations

## Host and output

## Bench, stores and results

## BUG-145 - Old migrations and the sidecar index decoder lose rows quietly

Sites: `src/db/migrate.rs`, `src/db/sidecar.rs`.
The v2 importer decodes `extra` and `metadata` independently and v24 recovers threads-only summaries; sidecar evidence readers refuse an invalid index. Payloads already skipped by v3 and source JSON already dropped by v24 cannot be recovered.
Reported by: wave 9 fixer (lateral).

## BUG-147 - The build script's Git reads run unsupervised

Sites: `build.rs`.
Worktree completion now stops on a HEAD read failure. The root `build.rs` still makes five direct Git reads (short HEAD, status, absolute and common Git dir, symbolic HEAD) because the runtime supervisor doesn't exist while Cargo builds it.
Enforcement: a shared capture core Cargo can compile independently, with one Git budget and bounded draining.
Reported by: wave 9 fixer (lateral).

## Worktree, deps and crit

## Visual projects and datasets

## BUG-168 - Fingerprints and drift messages carry build-script environment values

Sites: `src/check_cmd/binaries.rs`, `src/check_cmd/prepare.rs`.
The runtime index includes build-script environment values in fingerprint strings, and drift messages can print them.
Reported by: wave 12 fixer (lateral).

## BUG-171 - Build-time and runtime provenance reads still race or decode lossily

Sites: `build.rs`, `src/crit_cmd/mod.rs`, `src/history_cmd.rs`.
The build script emits only watch paths Cargo can read exactly, and Criterion brackets its status read with HEAD reads. Same-HEAD edits, a ref moving away and back, and edits after the last read can still race a measurement.
Reported by: wave 12 fixer (lateral).

## BUG-175 - Three comments overstate what their code guarantees

Sites: `src/lock/cgroup.rs`, `src/lock/report.rs`, `src/test_runner/deadline.rs`.
The cgroup setup comment says a later sweep leaves every unmarked group, while the sweep accepts an acquisition-shaped name on `EOPNOTSUPP`. The lock report says the unreadable count excludes processes older than the hold, though the timestamp calculation allows a margin and the fallbacks a wider range. The deadline comment says refreshes are bounded by the number of real tests, but any distinct reported name counts and a summary lets the next suite clear the seen set.
Reported by: wave 13 sweepers (lateral).

## BUG-176 - The watchdog backstop reads procfs before its window

Sites: `src/check_cmd/watchdog.rs`.
The backstop reads `/proc/self/stat` and `/proc/uptime` before starting its five-second cleanup window, so a stall in either can prevent the timed exit.
Reported by: wave 13 sweeper (lateral).

## BUG-177 - Scratch admission can reject an external directory

Sites: `src/bench/runner/mod.rs`.
With `.brokkr/link` pointing outside, the lexical check folds `.brokkr/link/../scratch` inside `.brokkr` while the filesystem resolves it outside, so a valid external scratch is refused.
Reported by: wave 13 sweeper (lateral).

## BUG-178 - Forwarded TESTNAME and -Z reach lanes unevenly

Sites: `src/check_cmd/prepare.rs`, `src/test_runner/invocation.rs`.
A Cargo-side positional `TESTNAME` is projected into serial preparation, while direct lanes carry it to the prebuild without projecting it into harness filters. Forwarding libtest `-Z unstable-options` can duplicate the runner-injected `-Z`, which libtest takes once.
Reported by: wave 13 fixer (lateral).

## BUG-179 - Small parsers accept empty or swallow errors

Sites: `src/target_platform.rs`, `src/db/migrate.rs`, `src/litehtml/cmd.rs`.
Both `--print target-libdir` paths accept whitespace-only output as an empty path. The v0 UUID backfill uses `filter_map(Result::ok)` and can swallow a stepping error. Litehtml validates native paths and then hands Node a `display()` spelling, so a non-UTF-8 path is checked under one name and opened under another.
Reported by: wave 13 fixers (lateral).

## BUG-180 - Unwind and race edges in capture, hashing and clean

Sites: `src/bench/lua.rs`, `src/preflight/digest.rs`, `src/clean.rs`, `src/test_runner/leader.rs`.
`capture_prints()` restores its thread-local capture only on normal return, so a caught unwind can leave later prints captured. `hash_file_stable` can block if a regular file is swapped for a FIFO between inspection and open. A maintenance-only scan failure stays in the run log, so routine clean can print `nothing to clean`. The test leader's pidfd poll fallback discards its error.
Reported by: wave 13 fixers (lateral).
