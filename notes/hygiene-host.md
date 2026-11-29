# Hygiene: host, environment, filesystem and output

Findings from the hygiene hunt: values with more than one owner, and assumptions about the host. Sibling files: `hygiene-cargo.md`, `hygiene-process.md`, `hygiene-stores.md`. Defects are in `bugs.md`. Nothing here has been verified.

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

## HOST-002 - HOME has several meanings in one invocation

Sites: `src/user_dirs/paths.rs`, `src/lock/mod.rs` (`lock_path`).
Within one brokkr process a relative `HOME` has one meaning (brokkr never changes its cwd), and the holder now hands its anchor to the rustc guard with the capability, so a holder and its compilers agree, except where the holder's `HOME` or cwd is not UTF-8 and the guard falls back to its own lookup. The litehtml cache path that Rust and Node resolve against different cwds is `hygiene-stores.md`'s (relative HOME). Still open, and a user decision under the config contract: two brokkr invocations with the same relative `HOME` from different directories use different locks, state, history and user config, since refusing or anchoring a relative `HOME` changes where setups that work today read and write. The per-site reasons for keeping each policy (redaction, deploy, `BROKKR_USER_CONFIG`) sit at those sites.
Enforcement: approval to refuse a relative `HOME` for brokkr state, or to keep it as given.
Reported by: lock, process-and-reservations, results-server-and-stores, config-cli-startup, host-fs-output, worktree-clean-git-deps, visual-projects, launch-and-install.

## HOST-006 - Startup OS inputs are captured in several places

Sites: `src/main_parts/bootstrap.rs`, `src/project.rs`, `src/context.rs`, `src/check_cmd/watchdog.rs`, `src/run_log.rs`, `src/sidecar.rs`, `src/utf8_path.rs`.
Project detection, setup, the CLI parser, watchdog history and log headers each obtain cwd or argv. The launcher keeps OS bytes, but the FIFO path getter refuses non-UTF-8. Run-env scrubbing relies on an unsafe early environment mutation with a single-threaded ordering assumption. A recognised serve-supervisor marker with a missing or malformed descriptor returns `None` and falls into public CLI parsing, losing the protocol error. For the panic itself see `bugs.md` (non-UTF-8 argv and env).
Enforcement: capture `args_os`, the environment and cwd once into a startup context. A lint restricting ambient argv and env access to the adapter. Parse the invocation mode once.
Reported by: config-cli-startup, host-fs-output, lock.

## HOST-007 - Non-UTF-8 paths survive some paths and change meaning on others

Sites: `src/runnables.rs`, `src/build_purpose.rs`, `src/build_purpose/environment.rs`, `src/main_parts/bootstrap.rs`, `src/target_platform.rs`, `src/rustflags.rs`, `src/launch/probed.rs`, `src/bench/view.rs`.
Sweep runtime environment paths, direct-test Cargo `[env]` overlays, the loader path, the compiler `sysroot` and `target-libdir` reports, and the sluggrs executable, output and font paths now stay native bytes, and sluggrs fingerprints fonts by their path bytes. Still open, all on the other side of a wire: the embedded nextest engine's two platform libdirs keep replacement text, since `nextest-runner` stores them as UTF-8 paths. Cargo JSON artifact and metadata paths carry only what Cargo reports as text. The sluggrs snapshot example parses `std::env::args()`, so a non-UTF-8 output or font argument panics there. The reasons sit at each conversion site.
Enforcement: native libdirs upstream in nextest, a lossless path field in Cargo's artifact and metadata formats, and `args_os` parsing in the sluggrs snapshot example.
Reported by: cargo-integration, launch-and-install, bench.

## HOST-008 - CPU budgets are resolved independently by each consumer

Sites: `src/cpu_topology.rs`, `src/cpu_topology/quota.rs`, `src/config_parts/check.rs`, `src/check_cmd/prepare.rs`, `src/check_cmd/nextest_lane.rs`, `src/host/cpu.rs`, `src/env.rs`.
Parallel libtest uses physical cores, affinity, cache topology and visible cgroup v2 quota. Nextest uses its own discovery. Hashing samples `available_parallelism().clamp(1, 8)` once for permits and again for workers, and a single-file hash bypasses the permits. The cache probe groups by `(package, core_id)` while `budget = "cores"` uses sibling masks. It assumes `index3` and picks the first usable domain without placing work there. Frequency and governor come from `cpu0` even if it is offline or excluded. CPU-list decoding expands ranges into a `BTreeSet` with no bound and accepts partial malformed lists. Missing sysfs degrades to logical parallelism and finally to four. Profile validation probes hardware at config load. See also `bugs.md` (CPU inventory).
Enforcement: one host topology snapshot with machine, affinity, cache and effective-budget fields, a bounded range type, and sysfs fixtures (multisocket, repeated core ids, quota-limited, sparse).
Reported by: check-orchestration, test-runner, config-cli-startup, host-fs-output.

## HOST-010 - Storage identity and unknown space vary by caller

Sites: `src/host/storage.rs`, `src/disk_gate.rs`, `src/health.rs`, `src/bench/host_trace.rs`, `src/env.rs`.
`env` and health group on mount and device strings. The gate deduplicates on the mount string and rereads the mount table for each candidate. Storage resolves `/dev` names and follows partition parents, while host trace starts from `st_dev` and follows a sysfs parent. Failed `statvfs` becomes zero total: an explicit unavailable row in `env`, a silent admission in the gate, a silent omission in check's pressure report. `env` says low data and scratch mounts make locked commands refuse, but the gate never probes them. The 5% admission and 10% state-pressure thresholds live in different modules, and neither checks inodes, write size or quota.
Enforcement: a typed mount identity and probe result, one disk-policy owner with named thresholds, and an explicit decision on unknown.
Reported by: host-fs-output.

## HOST-013 - Procfs facts are re-derived by every consumer

Sites: `src/process/mod.rs`, `src/process/table.rs`, `src/process/inflight.rs`, `src/lock/collector.rs`, `src/lock/presentation.rs`, `src/check_cmd/watchdog.rs`, `src/sidecar.rs`, `src/sidecar_fmt.rs`, `src/bench/host_trace.rs`, `src/serve/registry.rs`, `src/lock/hold_protocol.rs`.
`/proc/uptime` is parsed in the watchdog, lock collector, lock presentation and in-flight report with different precision and fallbacks. `_SC_CLK_TCK` is read again by the watchdog and sidecar rendering: 100 on failure in one, `None` in the helper, zero age in the watchdog. Sidecar normalises historical CPU ticks with the viewer's tick rate because evidence stores no source rate. Bench trace rereads the boot id and accepts any nonempty string, while process safety uses `BootId`. `ProcStat` drops a whole row on invalid-UTF-8 `comm`, maps invalid fields to absence and missing RSS to zero. Serve reimplements boot, PID-namespace and time-namespace discovery despite `HostScope::current`.
Enforcement: one procfs capability with typed boot, namespace, tick and uptime facts and explicit unknowns. Persist the tick rate with new evidence. Ban direct `_SC_CLK_TCK` outside the adapter.
Reported by: check-orchestration, lock, process-and-reservations, results-server-and-stores, host-fs-output, bench, worktree-clean-git-deps.

## HOST-016 - The disk gate guesses where builds write

Sites: `src/disk_gate.rs`, `src/env.rs`, `src/worktree.rs`, `src/build.rs`, `src/config_parts/parser.rs`.
The gate probes `<build root>/target` plus a nonempty ambient `CARGO_TARGET_DIR` and skips paths it can't probe. It doesn't resolve Cargo's config target, build dir, per-request overrides or the historical build's location. `env` reports a worktree slot's verified target first, then the host `target` key, then Cargo metadata. So the gate can refuse over a full unused disk or admit work onto a full real destination. The worktree cut adds a separate container probe. The gate deliberately excludes project state, which can still hold unbounded logs and caches.
Enforcement: give one admission check the planned write destinations from the build plan, and report unknown probes. See also `hygiene-cargo.md` (target and build dir isolation).
Reported by: cargo-integration, lock, config-cli-startup, host-fs-output, worktree-clean-git-deps, launch-and-install.

## HOST-018 - Atomic replacement's ownership and metadata policy is implicit

Sites: `src/atomic_write.rs`.
`Staged::stable` hands out a predictable sibling name, and its single-writer rule is only a comment. The module reopens the directory between write and publication, and drop removes a pathname rather than the inode it created. The pre-rename identity check is separated from rename by chmod and fsync. Ordinary replacement follows an existing symlink but replaces the link itself when the target is missing. Durable replacement refuses a final symlink but trusts intermediate links. Buffered temp files use `0o666` less umask when the target mode is inherited at publication or the explicit mode is absent. With a known explicit mode, creation uses that mode masked with `0o666` and narrowed by the umask. Streamed writers choose their own creation mode. Owner, group, ACLs and xattrs aren't carried, a failed mode read silently leaves defaults, and unsupported directory fsync is silent in the atomic tier.
Enforcement: keep the directory and staged-file capability through the transaction, make destination authority, temp permissions and durability explicit, and default to private staging.
Reported by: host-fs-output, convention-gates, visual-projects.

## HOST-020 - The digest cache trusts host metadata

Sites: `src/preflight/digest.rs`, `src/datasets/status.rs`.
Recording waits until the newer of mtime and ctime is over two seconds old by wall clock; a cache hit compares mtime, ctime, inode and size, omits device, and does not reapply that age gate. Remounts, stale network metadata and coarse timestamps can defeat the stamp. (A miss is read safely: `hash_file_stable` and `hash_file` both open through the shared nonblocking regular-file probe, and the stable reader checks device and inode after the read.) The cache file is read whole with no size limit, the initial load unlocked. Tree hashing converts relative names lossily, adds nothing for empty subdirectories, crosses mounts, and hashes the raw target bytes of a link inside the tree rather than what it points at. A save takes a blocking exclusive flock, re-reads and merges the whole file, calls `exists()` on every key, and atomically replaces the file, all under the lock. Pruning keeps every path that exists, whatever its age or count, and drops one whose metadata errors as if missing. Keys are canonical absolute paths, which carry personal home or delivery names.
Enforcement: a versioned byte-path tree codec with explicit traversal semantics that still verifies existing pins, filesystem-aware cache eligibility, an entry and byte budget with the cache read through the shared bounded reader, and a bounded save critical section.
Reported by: bench, host-fs-output, visual-projects, results-server-and-stores.

## HOST-022 - Output presentation has many small owners

Sites: `src/output/console.rs`, `src/history.rs`, `src/diagnostic.rs`, `src/cargo_env.rs`, `src/sidecar.rs`, `src/invalidate_cmd.rs`, `src/check_cmd/test_execution.rs`, `src/test_cmd/run.rs`, `src/test_cmd/display.rs`, `src/check_cmd/selection.rs`, `src/output/paths.rs`.
Quiet, forced and sidecar paths hand-spell padded tags while `tag_prefix` owns the rule elsewhere. History renders `83s` as `1.4m` where the shared renderer says `1m23s`. `cargo_env` has a private millisecond formatter and a hardcoded `30s`. Invalidate prints elapsed ms, sidecar summaries append raw `ms`, and typed provenance rounds to seconds. Producers build "failing command" lines by joining argv with spaces, losing argument boundaries, cwd and lane. Focused execution prints arguments before the JSON protocol options are added, and the direct reproduction omits the environment. Many diagnostics use `Path::display` where the contract calls for `output::path`. `output::path` is lossy, leaves relative input relative under `with_absolute_paths`, and that thread-local override doesn't restore on unwind. Short ids have several implementations, and a fixed eight-character hint can be ambiguous. The prefix lint misses `[serve]`, `[deps]`, `[wc]` and intermediate strings.
Enforcement: typed tag, severity, location, duration and command-event fields, one argv renderer (shell-quoted, redacted), and collision-aware short ids. A source rule for `Path::display` in diagnostics. Snapshot tests for layout boundaries.
Reported by: check-orchestration, test-runner, convention-gates, launch-and-install, lock, config-cli-startup, host-fs-output, results-server-and-stores, worktree-clean-git-deps, visual-projects, bench.

## HOST-023 - Output sinks bypass the channel or lack stream ownership

Sites: `src/test_cmd/display.rs`, `src/test_cmd/verdict.rs`, `src/env.rs`, `src/health.rs`, `src/results_cmd.rs`, `src/history_cmd.rs`, `src/litehtml/cmd.rs`, `src/install_step/mod.rs`, `src/serve/supervisor.rs`, `src/bin/results_server/main.rs`, `src/bin/results_server/deploy.rs`, `src/bin/rustc_guard.rs`, `src/main_parts/bootstrap.rs`.
Focused test live forwarders and the repeat buffer write directly to stdout and stderr, skipping teeing and status coordination, and repeats merge both streams into stdout. The repeat summary embeds its own `[test]` prefix. `env` and health tables use `println!` and `env` appends warnings to that stream. Results emits a notice through `println!` in its data renderer. Outline prints email previews via `print!` with no stdout reservation, so warnings interleave. Install and serve append notices outside the console policy. The results server logs with `eprintln!` and deploy with `writeln!`, each hand-spelling the process prefix with different write-error handling, and the logger can block an async request. The guard repeats its exec-failure renderer and code `127`, and its print exemption covers human stderr as well as handshake stdout. At top level, startup prints every `DevError`, including ones already printed, while check's selected mode suppresses the repeat. For stdout-reservation defects see `bugs.md` (sidecar, deps --json).
Enforcement: a data-stream mode on the command spec before any startup output, fallible injected writers with a deliberate broken-pipe policy, one diagnostic adapter per executable, and a text or structural rule reserving direct writes for console and subprocess protocols.
Reported by: test-runner, launch-and-install, lock, results-server-and-stores, config-cli-startup, host-fs-output, visual-projects.

## HOST-025 - Console and run-log state depend on call order

Sites: `src/output/console.rs`, `src/run_log.rs`, `src/lock/hold_protocol.rs`, `src/context.rs`, `src/cli/visibility.rs`, `src/main_parts/dispatch.rs`.
Quiet, stream reservation, status enablement, renderer, log file and log reservation are separate globals. `RunLog` infers nesting from a process-global `Option` and holds the reservation mutex across directory I/O, pruning and diagnostics. Log writes happen before renderer acquisition under a separate lock, so disk and screen order can differ. `detail_or_console` can see a log just before it closes. Worktree narration checks quiet before sending, so quiet removes it from the log too. `check`, `test` and `crit` reserve their own logs although dispatch already does. The `measure` log kind comment describes retired modes.
Enforcement: explicit session and stream ownership with a structured event fan-out. A typed `RunLogKind` with one reservation owner.
Reported by: host-fs-output, config-cli-startup.

## HOST-027 - Errors lose their operation, path or cause

Sites: `src/error.rs`, `src/preflight/digest.rs`, `src/output/child.rs`, `src/scope.rs`, `src/history_cmd.rs`, `src/maintenance.rs`, `src/reservations/launch.rs`, `src/cargo/rustc.rs`, `src/cargo/metadata.rs`.
`DevError::Reported` and `CargoEnv` carry a label and rely on an earlier side effect they can't prove happened. Plain `Io` keeps errno but often arrives without filename or operation, as in digest opens and reads. `Ending::WaitFailed(String)` becomes `DevError::Spawn`, losing errno and calling a wait failure a start failure. `From<rusqlite::Error>` flattens to strings. `io_error` in reservations rebuilds an `io::Error` from kind and text. Metadata enumerates `DevError` variants to clone errors, rustc turns unfamiliar ones into `Build`, and both recreate I/O errors from kind and text. Scope maps all Git-status failures to `Unknown`. `TreeSnapshot::write_file` returns an I/O error without the path. Maintenance treats unreadable directories as empty.
Enforcement: errors that carry action, identity, cause and evidence, rendered once at the boundary. A scoped rule against stringifying a typed error before it crosses its API.
Reported by: host-fs-output, results-server-and-stores, process-and-reservations, cargo-integration, config-cli-startup.

## HOST-029 - The tunables inventory is partial

Sites: `reference/check-internals.md` (platform tunables index), `src/test_runner/ceilings.rs`, plus every subsystem below.
An index exists, and `ceilings.rs` asserts ordering at compile time. It omits, per hunter:
- check: the watchdog's 1 s poll, 100 ms kill sweep and 2 s report budget, 10 ms listing polls, the hash worker cap, the 40-line signal tail, 30-day timing retention, nextest's zero retries, first failure and zero grace, and renderer limits.
- test runner: 2 s drain in two owners, 100 ms pipe poll, 10 ms ticks, 50 ms waits, 5 s hello, 64 KiB receive, 30 s gate wait, 250 ms shim settle with 5 ms poll, 5 s evidence lead, 250/500 ms cutoffs, 4,096 tasks, 64 KiB per task file, eight collectors, 60 s pending grace, three reap passes, the five-test filter floor, 40-line crash tail.
- convention gates: per-phase ceilings, the serial script `-10 s` with a 1 s floor, capture caps (1 MiB script, 16 MiB plain, 128 MiB Cargo), five note lines of 240 chars, the 200-char excerpt, an 8,000-byte NUL probe after a full read, 5 s tree restore, and 2 s / 20 ms config takeover.
- cargo: `[cargo_env]` 30 s, 4 KiB and 16 KiB, `Duration::MAX` probes, the doctest floor and disk headroom, with no cumulative evaluator bound.
- lock: queue heartbeat, pending grace and join attempts, kill confirmation, collector refresh (750 ms floor against a ~500 ms client sleep and a 2 s cache-age tolerance, while the manual claims under one second), record and report limits, cgroup traversal, activity bounds, label clipping, and no size cap on the guard and status record readers.
- process: reservation wait, grace and poll, the 256-entry group table, traversal bounds (256, 64, 65,536), procfs byte budgets, and unbounded trim and probe policies.
- bench: 3 iterations, 10,000 rounds and 100,000 slots, 10 ms Lua stop poll, 100 ms host sampling, 30 s report-stop grace, 1 MiB previews, 64 KiB and 16 MiB stderr tails, 16 MiB and 128 MiB reports, 1 GiB scan and 8 MiB warm windows, 2 s borrow release, 5 s SQLite busy, and display caps (40-char cells, six config changes, 2,000-char stderr).
- results server: 64 KiB header buffer, 1 KiB reservation unit, 100 ms accept retry, the host-sized Tokio pool, deploy's 300 s and 10 s budgets with 100 ms to 2 s backoff, and the client's 10 s, 330 s, 3 s and 10 s.
- sidecar: 1 MiB pipe request, 4 and 16 MiB drains, the call census, 1 s clock tolerance, 1 s suspend notice, 10 ms namespace retry.
- worktree, clean and serve: `worktree_keep`, 5% disk floor, 1,024-byte LFS cutoff, the LFS warning's path sample size, ccu's 120 s, 240 and 730 days, and serve's 15 s, 5 s, 10 s and 3 s waits, 50 and 100 ms polls, 64-byte names, 4-char stop prefix and 20-line tail.
- visual: two separate 600 s installs, 30 s navigation, 10 s HTTP inactivity, five redirects, 20 MiB responses, a 128 MiB / 512-entry image cache, the 600 px viewport, fallback sizes, a 3 px tracking rule, the Chrome 126 user agent, and outline widths.
- CLI defaults: results 20, history 25, outline depth 4, wc 800 and serve 60/5 are repeated in help text.
Some couplings are unchecked: the client's 330 s attempt against a 20 s read window, egress left out of the server's phase assertion, and the 2^53 exact-integer bound plus the 16 MiB and depth-64 caps spelled across layers in bench.
Enforcement: typed policy catalogues per owner (purpose, unit, default, override) that generate the index and expose effective values. Inject clocks and sleepers. A source rule against new policy literals at call sites. Assert the relationships between coupled values.
Reported by: all thirteen scopes.
