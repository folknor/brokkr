# Later

Things brokkr might do one day. Each would make the project claim something it does not claim today, so none is a defect. They came out of the hygiene hunt's findings documents at triage. No truth guarantee.

## Terminal width and escaping policy

The status line fits the terminal in display cells and prints control characters as `?`. Nothing else does. Persistent output has no line-length or control-character policy, table widths count bytes or scalars rather than display cells, lock indentation has no width bound, and byte formatting differs between the lock report and the console. A policy would separate operator text, lossless data and private evidence in the types and give the renderer width and escaping rules. Sites: `src/output/console.rs`, `crates/paths/src/lib.rs`, `src/bench/results/table.rs`, `src/output/table.rs`, `src/lock/report.rs`.

## Kernel capability probing at startup

`setpgid`, `/dev/tty`, serve's boot and namespace identity, `renameat2` exchange and no-replace, directory fsync, `faccessat2`, `mmap` and `mincore`, pidfds and `/proc/self/exe` are all discovered at the operation that needs them. A startup capability record would distinguish absence from a failed probe and let admission refuse early. Sites: `src/shutdown.rs`, `src/serve.rs`, `src/cargo_config_strip/transaction.rs`, `src/bench/cache.rs`, `src/test_runner/harness_shim.rs`, `src/launch/helper_main.rs`.

Install copy steps discover rename and directory fsync support during the operation. A preflight probe would write to the destination parent before admission. See `src/install_step/transaction.rs`.

## Capture and spool quotas

Ordinary Cargo streams have byte caps, but the test runner, newline assembly, shim blocks, repeat buffers, parallel lane captures, script-check captures and evidence queues grow with their input, and bench and reservation spools, descriptors and records have no per-call or per-iteration bound. Quotas would add byte, line, record and identity budgets at each owner and bounded queues. Sites: `src/output/child.rs`, `src/test_runner/`, `src/check_cmd/parallel.rs`, `src/script_check.rs`, `src/reservations/iteration.rs`, `src/reservations/store.rs`.

## Bench resource caps

Each bench child writes full stdout and stderr spools and can write a full report before its size is checked. Call count, scratch bytes, handles, live spool bytes and the time a run may sample have no aggregate cap, and binding builds the full Cartesian product before rounds enforces its slot bound. What a run keeps is bounded across its children: sidecar samples, FIFO records and call-id census entries, hotpath reports, stderr tails and periodic host readings each have a run-wide budget. Iteration-level quotas would check bounds before expansion and reads. Sites: `src/reservations/iteration.rs`, `src/bench/params.rs`, `src/bench/runner/rounds/mod.rs`, `src/bench/library.rs`, `src/bench/lua.rs`, `src/sidecar.rs`.

A two-competitor invocation with two independent 300-key scalar fans creates 180,000 arms, running the pure hooks for each, for a schedule that cannot fit 100,000 slots. `plan::intern` also searches the accumulated keys linearly for each arm. The known round and competitor counts could stop the expansion as soon as the excess is provable.

## Naming a run's rounds invocation in its own view

`brokkr results UUID` prints no invocation ID, slot or phase for a run that `brokkr bench --rounds` stored, and neither does the table. `brokkr bench` prints the ID in its last line, and `--compare` names the invocations that measured both of its commits under a row's key; otherwise the way from a stored run to `brokkr results --invocation ID` is to read `document` in the output of `--json`. One field in the view would do, with the invocation ID, the round, the competitor and the workload, or the build for a build-phase run. The run in hand holds all of it. Sites: `format_single` in `src/bench/results/single.rs`, `docs/commands/results.md`.

## Combining several rounds invocations

No view combines several `brokkr bench --rounds` invocations, and none lists them. `brokkr results --invocation ID` summarizes one, and `--compare` only names the invocations that measured both of its commits under a row's key. A combined view would take the invocations the operator names, match competitors by full commit and cells by workload, show each invocation's contribution and missing cells, compute paired differences only within one invocation's round, and say when hosts, configs or builds differ. A plain pooled median would mislead: with a fast host giving A 100, 100, 100 and B 110, and a slow host A 200 and B 210, 210, 210, every round has B 10 slower and the pooled medians say 110% slower. A listing of a project's invocations is the smaller half. Sites: `src/bench/results/rounds.rs`, `BenchReader::invocation` in `src/bench/results/mod.rs`, `ResultsCmd` in `src/cli/schema.rs`, `docs/commands/results.md`.

## A lockfile digest for a workspace member's bench

A script bench whose build directory is a member of a workspace declared above it records its lockfile as `unmanaged`, with no digest. `conventional` in `src/worktree_lock.rs` answers whether brokkr may seed `Cargo.lock` there, and `digest` takes the same answer as a reason not to read one. So two such runs whose workspace lockfiles differ compare without the `root Cargo.lock differs:` line. The missing digest is documented for an unmanaged layout. `brokkr crit` digests the lockfile at the workspace root Cargo metadata reports, which a script bench could do too without changing what is seeded. Found by reading the code, not reproduced. Sites: `src/worktree_lock.rs`, `src/bench/runner/mod.rs`, `docs/commands/results.md`, `reference/bench-store.md`.

## Recording where a command ran

A row in `history.db` has the command, the project name, the commit and the dirty state, but no directory, and `-C` options are left out of the recorded command. The lock and queue records have the state root and not the build root. So two checkouts under one parent `brokkr.toml`, at the same commit, leave identical rows, and an `install` in a tree with no `brokkr.toml` leaves a row that names no tree. A directory column would need a `history.db` schema change with home redaction. Recording it for bench runs would also put local paths on a results server, which is a separate decision. Sites: `record_history` in `src/history_cmd.rs`, `src/history.rs`, `identity_of` in `src/lock/hold_protocol.rs`.

## Refusing to build a program's peers from a changed tree

`run --with` and a named program's `with` list hand the program the commit and dirty state of each peer's checkout, so the program can refuse after the builds. It cannot make brokkr refuse before building, which natle asked for on its release bundle. That needs an opt-in key on `[program.NAME]` and answers to what an unknown state does, whether every peer is admitted before the first build starts, whether an untracked seeded `Cargo.lock` in a `--with-commit` worktree counts, and what a stack that reuses one build does. Sites: `src/launch/peers.rs`, `src/main_parts/bootstrap.rs`, `src/stack/once.rs`, `src/serve.rs`.

## Non-UTF-8 paths in lease records

FIFO creation and the child environment carry native filesystem bytes, but `Resource` in `src/reservations/store.rs` serializes `PathBuf` fields as JSON. A UTF-8 scratch alias resolving to a non-UTF-8 directory therefore fails record serialization before the FIFO is created, and so does a mutation claim on a non-UTF-8 entry. A lossless native path representation would support them end to end, and would need to keep reading the existing records.

## External images in the background shorthand

`litehtml prepare` removes external URLs from `background-image`, which is all its page promises. The `background:` shorthand keeps them, so a prepared fixture can still fetch a remote image that way. Covering the shorthand would make the promise that prepared fixtures never fetch a background image. In a stylesheet PostCSS refuses, the pattern fallback also keeps layered backgrounds with an external URL. Site: `rewriteStyles` in `scripts/litehtml-prepare/prepare.js`.

## A target option for deps

`deps` audit and focus always project the metadata graph for the host. A target option would project for another platform, through the same filter `cargo metadata --filter-platform` applies, which the live differential test already pins. Feature resolution would stay one unfiltered snapshot. Sites: `src/deps/mod.rs`, `src/cargo/metadata.rs`, `src/deps/focus.rs`, `docs/commands/deps.md`.

## Retention for durable stores

`bench.db`, history and visual history are append-only; snapshots and rustflags caches accumulate until an explicit clean; the sidecar and results server log every repeat. A retention or archival policy per store (history is an operator decision), quotas for regenerable caches and rate-limited diagnostics would bound them. Sites: `crates/bench-store/`, `src/history.rs`, `src/visual/db.rs`, `src/runnables.rs`, `src/sidecar.rs`, `src/bin/results_server/http.rs`.
