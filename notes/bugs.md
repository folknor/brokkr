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
Both stray censuses now check the snapshot's completeness: explicit `strays` warns once and makes no empty claim, automatic reaps log the gap and act only on verified candidates, and serve confirms an empty census with a second one. Procfs can still omit a process forked during a walk or living outside the caller's PID namespace view; strict serve containment would need a delegated per-generation cgroup.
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

## Worktree, deps and crit

## Visual projects and datasets

## BUG-179 - Small parsers accept empty or swallow errors

Sites: `src/target_platform.rs`, `src/db/migrate.rs`, `src/litehtml/cmd.rs`.
Both `--print target-libdir` paths accept whitespace-only output as an empty path. The v0 UUID backfill uses `filter_map(Result::ok)` and can swallow a stepping error. Litehtml validates native paths and then hands Node a `display()` spelling, so a non-UTF-8 path is checked under one name and opened under another.
Reported by: wave 13 fixers (lateral).

## BUG-181 - Fixture lint reports and drift checks miss two cases

Sites: `src/check_cmd/member_check.rs`, `src/check_cmd/fixture_lint/lock.rs`.
Member-check's initial workspace metadata query is missing from `--commands` output, and the fixture lock drift check follows symlinks, so a replacement symlink whose target has identical bytes passes.
Reported by: wave 14 fixer (lateral).

## BUG-182 - A rejected CONNECT handshake counts as an uncertain publication

Sites: `src/bench/remote.rs`, `src/bench/publication.rs`.
A proxy that refuses the CONNECT does so before the POST is sent, yet the transport classifier treats it as uncertain, which can grant the extra retry. Classifying it as proved unsent would remove that retry, a policy decision still open.
Reported by: wave 14 fixer (lateral).

## BUG-183 - Litehtml records checkout cleanliness only at run start

Sites: `src/litehtml/cmd.rs`.
Sluggrs checks the checkout is clean again at completion; litehtml checks only at start, so an edit during a run can approve against a run recorded as clean.
Reported by: wave 14 fixer (lateral).

## BUG-184 - The lock activity snapshot treats poisoned mutexes as unavailable

Sites: `src/lock/observe.rs`.
The descriptive snapshot reports poisoned activity, marker and narration mutexes as unavailable instead of recovering their values, unlike child status publication.
Reported by: wave 14 fixer (lateral).

## BUG-185 - Build verification hashes artifacts on Cargo's stdout drain

Sites: `src/check_cmd/test_execution.rs`, `src/test_runner/run.rs`.
The serial build verifier hashes artifacts synchronously on the drain thread, so a blocked hash can delay the later drain join past its grace.
Reported by: wave 14 fixer (lateral).

## BUG-186 - Some file opens can still wait on a FIFO, and the build script waits on rustc

Sites: `src/scope.rs`, `src/rustflags.rs`, `src/preflight/digest.rs`, `build.rs`.
The tree snapshot reader, the rustflags config reader and `compute_file_digest` open with a blocking open, so a FIFO swapped in can hang them; the shared `fs_probe::open_regular` covers the other readers. The root build script's launch-helper `rustc` invocation still waits synchronously with no deadline.
Reported by: wave 14 fixer (lateral).

## BUG-187 - Malformed Cargo JSON diagnostics echo the raw line

Sites: `src/cargo_json.rs`.
A diagnostic for an unparseable Cargo JSON line can echo the raw input, which can carry environment values or other unbounded text into the console.
Reported by: wave 14 fixer (lateral).
