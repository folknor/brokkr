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

## BUG-007 - Build-error scan falls back to stderr text before Cargo's status record

Sites: `src/test_cmd/verdict.rs`, `src/test_cmd/display.rs`.
A missing doc-only banner no longer loses diagnostics. The stderr heuristic remains when Cargo exits with no usable status, banner or test activity, since Cargo can fail before emitting its record.
Reported by: test-runner.

## BUG-132 - Collector's unreadable-process count can include older processes

Sites: `src/lock/collector.rs`.
The holder-side sampler now cuts at the hold's start in raw ticks. When only the holder process's start is known, processes started between process start and hold start can count, and with neither start known, older processes can count too.
Reported by: wave 5 reviewer (lateral).

## BUG-158 - Sidecar compare skips the second operand check, and a dangling scratch ancestor passes the preview

Sites: `src/sidecar_cmd/mod.rs`, `src/bench/runner/host.rs`.
If the first compare side resolves to no data, the handler returns before checking a malformed `/ITER/CHILD` suffix on the second. The bench scratch preview now catches a dangling container symlink but not a dangling ancestor of it.
Reported by: wave 11 fixers (lateral).

## Convention gates

## Cargo integration and launch

## BUG-037 - Some data and notice writes stay best-effort

Sites: `src/output/console.rs`, `src/main_parts/bootstrap.rs`.
Build, passthrough, history and results output now propagate write errors, and a failed run log closes and warns once. `--version` and `install --names` still use the best-effort writer and warn without changing exit status, and operator notices such as empty-result messages stay best-effort.
Reported by: launch-and-install, results-server-and-stores, config-cli-startup, host-fs-output.

## Lock, process and reservations

## BUG-137 - Cgroup setup ends its mount search on some errors

Sites: `src/lock/cgroup.rs`.
Setup now tries other mounts of a verified parent after access and path errors, and counts distinct PIDs. Other entry errors and post-migration verification failures still end the search, and the alias probes are synchronous with unmeasured cost.
Reported by: wave 8 fixer (lateral).

## BUG-160 - Host stamps and history Git reads can disagree in time

Sites: `src/bench/results/host.rs`, `src/history_cmd.rs`.
History brackets its status read with HEAD reads and results omit future timer stamps. A checkout that changes before sampling, moves away and back, or changes files under one HEAD still escapes.
Reported by: wave 11 fixer (lateral).

## BUG-162 - Outline prepares its cache first and can mix install output into data

Sites: `src/litehtml/cmd.rs`, `src/main_parts/bootstrap.rs`.
Outline now checks its input first and reserves stdout. `prepare` and `html-extract` still initialise the cache before checking their input paths.
Reported by: wave 11 fixer (lateral).

## BUG-144 - Descendant signal errors and wide cgroup trees

Sites: `src/shutdown.rs`, `src/lock/cgroup.rs`.
Hard kill now keeps descendant identities through reparenting, reports signal errors and the cgroup walk budgets 4,096 directories. A process that leaves before any census sees it can still escape unless the group-and-launch-token sweep finds it, and the check watchdog still reports only a best-effort count.
Reported by: wave 9 fixers (lateral).

## Host and output

## BUG-128 - Physical-core count can undercount on multi-die packages

Sites: `src/cpu_topology.rs`.
Both default counts prefer SMT sibling masks. The package and core fallback can still undercount when masks are missing or disagree and dies reuse ids.
Reported by: wave 5 fixer (lateral).

## Bench, stores and results

## BUG-139 - Distribution repair cannot reach files that already dropped the source

Sites: `src/db/migrate.rs`.
The v24 upgrade now restores the original fields when the stored values match the old zero fallback. A file that already dropped `runs.extra` keeps the zeros, since a stored zero can be a rounded wall; rows whose statistics differ from the fallback or whose preservation key is taken are left alone too.
Reported by: wave 8 fixer (lateral).

## BUG-145 - Old migrations and the sidecar index decoder lose rows quietly

Sites: `src/db/migrate.rs`, `src/db/sidecar.rs`.
The v2 hotpath importer recognises only reports with a `functions_timing` or `functions_alloc` key, so a threads-only report loses its summary. The v2 JSON migration drops row-decoding errors with `filter_map(Result::ok)`, skipping both `extra` and `metadata` for that row. The shared sidecar index decoder maps negative indices to zero in the clock-outlier and other evidence readers.
Reported by: wave 9 fixer (lateral).

## BUG-147 - The build script's Git reads run unsupervised

Sites: `build.rs`.
Worktree completion now stops on a HEAD read failure. The root `build.rs` still makes five direct Git reads (short HEAD, status, absolute and common Git dir, symbolic HEAD) because the runtime supervisor doesn't exist while Cargo builds it.
Enforcement: a shared capture core Cargo can compile independently, with one Git budget and bounded draining.
Reported by: wave 9 fixer (lateral).

## Worktree, deps and crit

## Visual projects and datasets

## BUG-164 - Cargo env evaluation kills a group after reaping its leader

Sites: `src/cargo_env.rs`, `src/output/child.rs`.
The evaluator sends a numeric process-group SIGKILL after the capture runner has reaped the shell, which can target a reused group id.
Reported by: wave 12 fixer (lateral).

## BUG-165 - An old rustdoc placeholder can stop a later refresh

Sites: `src/rustdoc_check.rs`.
Cargo includes an expected output in `filenames` when it already exists, so an old placeholder can make a later `--check` run skip refreshing its mtime and leave the doc unit dirty.
Reported by: wave 12 fixer (lateral).

## BUG-166 - Target facts accept an empty cfg report

Sites: `src/target_platform.rs`.
`TargetFacts::query_with` accepts an empty successful cfg report, and the parser treats missing values for recognised keys as false, which can turn a failed probe into a definite selector decision.
Reported by: wave 12 fixer (lateral).

## BUG-167 - Holder and guard reads of the lock file are unbounded or can block

Sites: `src/lock/record.rs`, `src/bin/rustc_guard.rs`.
The holder-record reader reads the whole record twice per stability attempt with no byte cap. A FIFO at `brokkr.lock` can block the guard's auth read before its nonblocking flock probe.
Reported by: wave 12 fixers (lateral).

## BUG-168 - Fingerprints and drift messages carry build-script environment values

Sites: `src/check_cmd/binaries.rs`, `src/check_cmd/prepare.rs`.
The runtime index includes build-script environment values in fingerprint strings, and drift messages can print them.
Reported by: wave 12 fixer (lateral).

## BUG-169 - Supervisor and serve lose wait detail and scan widely

Sites: `src/output/child.rs`, `src/serve.rs`, `src/test_runner/run.rs`.
`leader_exited` erases the original `waitid` errno. Serve inspects the whole registry before resolving an explicit id, so each abandoned generation can cost a carrier census. The main test runner joins its drains after a wait error but lacks the listing path's group cleanup.
Reported by: wave 12 fixers (lateral).

## BUG-170 - Stat-only stamps and fallback paths can name the wrong thing

Sites: `src/cargo/metadata.rs`, `src/reservations/guard.rs`, `src/reservations/launch.rs`, `src/reservations/store.rs`.
The stat-only cache stamp can pick an earlier `PATH` candidate with any execute bit that Cargo's spawn would skip. Reservation guard and launch fall back to `/` when `current_dir()` fails, and private-parent inspection flattens errors.
Reported by: wave 12 fixers (lateral).

## BUG-171 - Build-time and runtime provenance reads still race or decode lossily

Sites: `build.rs`, `src/crit_cmd/mod.rs`, `src/history_cmd.rs`.
The build script trims and lossily decodes Git directory paths used by rerun hints. Criterion's automatic baseline naming reads HEAD only before status.
Reported by: wave 12 fixer (lateral).

## BUG-172 - Runner preflight reads Cargo config several times, and serve saves jobserver strings

Sites: `src/launch/runner.rs`, `src/serve.rs`.
Launch preflight reads the Cargo config chain twice, and a cfg runner can cause a third read, so one decision can combine file versions. Serve's saved environment can include live jobserver strings its detached supervisor lacks descriptors for.
Reported by: wave 12 fixers (lateral).

## BUG-173 - A sidecar comment cites a missing topic, and the contract comment omits fstrim

Sites: `src/sidecar.rs`, `src/bench/runner/contract/mod.rs`.
`src/sidecar.rs` cites a `library` topic absent from the catalogue. The contract runner comment says contract tests run only `validate` and `preflight`, though the lifecycle also invokes `fstrim()`.
Reported by: wave 12 fixer (lateral).

## BUG-174 - Bench result views show eight-digit commits

Sites: `src/bench/results/mod.rs`.
The results views' private `short_commit` shows eight hex digits while the banner, stamps and visual records now use nine.
Reported by: wave 12 reconciler (lateral).
