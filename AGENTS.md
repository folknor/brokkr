# brokkr

Shared development tooling for pbfhogg, elivagar, nidhogg, litehtml-rs, sluggrs, ratatoskr, piners, dellingr, and many other projects.

## How it works

Invoked as `brokkr` from any project root. Reads `brokkr.toml` for project detection (`project = "foo"`), looked up in the working directory or its immediate parent; `brokkr -C DIR` acts as if started in `DIR`. Commands are gated by project: `brokkr --help` lists only the ones that apply, and a hidden subcommand still parses but is refused before its handler runs.

## Detailed docs

These files are not auto-loaded - read them on demand based on what the user asks. Don't `wc` them before reading - just Read them.

The `docs/` files are also compiled into the binary as `brokkr man <topic>` (bare `brokkr man` lists the current project's topics, filtered by the CLI's `Visibility`; every topic opens by name anywhere); the `reference/` files are not. When editing this list, update `TOPICS` to match. A doc with 8+ `##` sections is section-addressed (`brokkr man conventions script_check`; bare `brokkr man conventions` lists them), slugs derived from the headings (`src/man/sections.rs`), so keep one subject per `##`.

- `reference/how-to-write-docs.md` - house rules for prose and headings in `docs/` and `reference/`. Read before editing either tree.
- `reference/output.md` - operator output channel conventions.
- `docs/brokkr.toml.md` - config core: location, the user-wide layer, `include`, host sections and the top-level keys and tables.
- `docs/brokkr.toml.conventions.md` - convention gates: gremlins, textlint, script checks, manifest, rustdoc, fixture lints, dependency rules.
- `docs/brokkr.toml.bench.md` - script bench config: `[bench.*]`, params and binding, the resolved view, `[bench_params.*]`, `[data]`, `bench_lib`, the `bench` check phase.
- `docs/brokkr.toml.sweeps.md` - `[[check]]` and `[[lint_sweep]]` sweeps, `[test]` profiles, `[[quarantine]]`.
- `docs/brokkr.toml.datasets.md` - the datasets config block.
- `docs/commands/check.md` - using `brokkr check`.
- `docs/commands/check.test-lanes.md` - check's test phase and its lanes, the test environment, and the test scratch allocator sibling projects can depend on.
- `docs/commands/check.hygiene.md` - time ceilings, `brokkr lock` and the lock queue, `brokkr kill`'s scope, strays and orphans, the rustc guard.
- `reference/check-internals.md` - how the check/test pipeline is built. Read before changing it.
- `reference/cargo-front.md` - `brokkr-cargo`, the cargo front end: the plan it writes, what it guarantees, moving the cargo it links. Read before changing `cargo-front/` or `crates/build-plan/`.
- `docs/commands/test.md`, `clippy.md`, `deps.md`, `crit.md`, `run.md` (also `build`, `install`), `serve.md`, `clean.md`, `results.md` - those commands.
- `docs/commands/stack.md` - `brokkr stack`: development stacks up, restarted and down, the grouped listing.
- `reference/stack.md` - how stacks are built: plan digest, the per-user state, the operations, ownership, the CLI. Read before changing `src/stack.rs` or `src/stack/`.
- `docs/commands/lock-run.md` - `brokkr lock run`: any command under the global lock, its exit statuses, stopping it. Read before changing `src/lock_run.rs`.
- `docs/commands/fstrim.md` - `brokkr fstrim`: sync and trim under the lock, and the root-owned `brokkr-fstrim` helper it runs. Read before changing `src/fstrim.rs` or `src/bin/fstrim_helper.rs`.
- `docs/commands/bench.md` - `brokkr bench NAME`: running a script bench, its builtins, what a run stores.
- `docs/commands/measure.md` - the sidecar profiler, the marker FIFO and `brokkr sidecar`.
- `docs/commands/output-channels.md` - where a run's output goes.
- `reference/bench-store.md` - the store of script-bench runs and the results server wire contract. Read before changing `crates/bench-store/`.
- `reference/results-server.md` - how `brokkr-results-server` is built. Read before changing `src/bin/results_server/`. Running it: `docs/results-server.md`.
- `reference/measure-harness.md` - the child supervisor, sidecar internals and the SQLite store lifecycle. Read before changing `src/sidecar.rs` or `src/sqlite_store.rs`.
- `reference/bench-resources.md` - what a script-bench iteration owns: leases, admission, handles, placement. Read before changing `src/reservations/iteration.rs` or `src/bench/resources.rs`.
- `reference/clean.md` - clean's ownership rule, disk gate, store maintenance and worktree purge. Read before changing `src/clean.rs` or `src/clean/`.
- `reference/build-store.md` - where builds are kept in a target directory, and what decides how long. Read before changing `crates/build-store/`, `src/build_store.rs` or `src/snapshots.rs`.
- `reference/crit.md` - crit's design decisions and the failure each prevents. Read before changing `src/crit_cmd/`.
- `reference/deps.md` - deps internals: phase model, metadata graph, ccu shell-out, publish-cycle walk. Read before changing `src/deps/`.
- `docs/commands/visual.md` - project-specific commands.
- `reference/visual-projects.md` - internals of the visual projects' commands. Read before changing `src/visual/`, `src/litehtml/` or `src/sluggrs/`.
- `docs/projects/*.md` - per-project commands and internals; pbfhogg uses script benches and generic commands.

## Architecture

A workspace rooted at the `brokkr` package: the `brokkr` binary, plus the `brokkr-rustc-guard` and `brokkr-results-server` bins, which mount nothing and reach shared brokkr code only through workspace crates, and the self-contained `brokkr-fstrim` helper. Internal `publish = false` crates live under `crates/`, each a default member that inherits `[workspace.package]` and `[workspace.lints]` and declares its `[lib]` explicitly. No source file uses `include!`. Each file's `//!` module doc says what it owns; read it before changing the file. The landmarks:

- `src/main.rs`, `src/main_parts/` - startup and dispatch. `src/cli/` - clap schema, and `visibility.rs`'s `CommandSpec` catalogue, which drives the project gate, help visibility, lock policy, worktree selection and man topics.
- `src/check_cmd/`, `src/test_runner/`, `src/test_cmd/`, `src/build_purpose/` - the check/test/clippy pipeline.
- `src/front/` - the one way to a build: it turns cargo arguments into a request for `brokkr-cargo`, keeps the result in the build store, and lists what the config asks to keep.
- `src/config.rs`, `src/config_parts/` - config schema, composition, project sections.
- `src/output/` - console and child-process runners; every spawn goes through `process/spawn.rs`'s `ChildPolicy`.
- `src/process/owned_child.rs` - the one owner of a spawned child: exit observation, reaping, signals. Both supervisors (`src/output/child.rs`, `src/test_runner/`) build on it.
- `src/launch/` - how `run` launches a program: cargo runs it through the embedded static `brokkr-launch` helper (`helper_main.rs`, compiled by `build.rs`, not a cargo target).
- `src/lock/`, `src/hold.rs`, `src/guard.rs`, `src/stray.rs`, `src/test_orphans.rs` - the global lock, compile capability, rustc guard and reapers. `crates/lock/` (`brokkr_lock`) is the protocol the holder and the guard share: wire literals, tokens, the `auth` line codec and its read budget, the flock probe, the lock layout and the HOME rules.
- `crates/policy/` (`brokkr_policy`) - the `declare!` macro and the `Policy` and `Value` types every policy catalogue uses; `src/policy.rs` is the CLI's index over the catalogues.
- `crates/sqlite/` (`brokkr_sqlite`) - the SQLite lifecycle every store shares: connection policy, ownership stamps, journal modes, transactions, and the literal search predicates and `LIKE` patterns. `crates/cargo-flags/` (`brokkr_cargo_flags`) - Cargo's flags-value codec, shared by `src/rustflags.rs` and the bench store.
- `src/sidecar.rs` - the sidecar profiler. `src/sqlite_store.rs` - brokkr's side of the shared SQLite lifecycle: errors and private-copy read views for command history, the visual stores and the check runtime budget. `src/hotpath.rs` - hotpath report data and its parser, rendered by `src/hotpath_fmt.rs`. `crates/marker-fifo/` (`brokkr_marker_fifo`) is the marker FIFO wire codec, std only with no dependencies so sibling producers can take it by path or git: the versioned record grammar the sidecar decodes, the canonical encoder and single-write emit, and the frozen per-version corpora. `crates/marker-report/` (`brokkr_marker_report`) is what those producers report beside the FIFO, their delivery counts and declared clocks, in shared memory; it holds both ends and takes libc and the codec only, so siblings can take it the same way. `crates/bench-store/` (`brokkr_bench_store`) is the per-user store of script-bench runs and its wire contract, served over HTTP by `src/bin/results_server/` and reached by `src/bench/remote.rs`. `crates/results-client/` (`brokkr_results_client`) is the results server's URL rules and GET construction, shared by that client and the server's deploy probe; it carries ureq so the store does not.
- Small shared leaves: `crates/paths/` (`brokkr_paths`, the operator path renderer `output::path` re-exports, std only so the guard can take it), `crates/provenance/` (Git object IDs and cleanliness, also a build-dependency of `build.rs`), `crates/build-stamp/` (the ELF build stamp reader), `crates/build-store/` (`brokkr_build_store`, the builds in a target directory, their attempts, closures, collection and budget), `crates/fs-regular/` (the pinned regular-file opens `fs_probe` re-exports), `crates/server-policy/` (the results server's policy catalogues), `crates/test-scratch/` (`brokkr_test_scratch`, the test scratch allocator every member's tests and sibling projects take as a dev-dependency, each crate declaring its own owner; `src/test_scratch.rs` holds the binary's owner, its cargo fixtures and the process-global test lock), and three the guard shares with the CLI: `crates/child-env/` (the reserved child environment keys and their policy sets), `crates/exec-fd/` (descriptor inheritance across exec) and `crates/rustc-args/` (rustc's option arity, which the guard's tests hold its classifier to).
- `cargo-front/` - `brokkr-cargo`, a program that links cargo to compile part of a resolved graph and to say beforehand which directories it uses. A workspace of its own with its own lockfile and `brokkr.toml`: check it with `brokkr -C cargo-front check`. `crates/build-plan/` (`brokkr_build_plan`) is the request, plan and outcome it exchanges with brokkr.
- `src/removal.rs` - the one recursive remover and the tally of space freed. See `reference/clean.md`.
- `src/bench/` - script benches: `runner/` runs `brokkr bench NAME`, `lua.rs` and `lua/` are the only seam to the dellingr VM.
- `src/<project>/` - project-specific commands (only the visual projects have one).

## Shared commands quick reference

- `check` / `test` - the validation pipeline. A markdown-only dirty tree runs the prose phases only.
- `bench`, `clippy`, `deps`, `crit`, `run` / `build` / `install`, `serve`, `stack`, `clean`, `results` - see their docs above.
- `man [TOPIC] [SECTION...]` - read the bundled docs.
- `env` - selected `brokkr.toml` path and `project` value or `project cfg: none found`, host facts, tool versions, datasets, and brokkr's own store sizes.
- `wc [threshold]` - tracked `.rs` files over `threshold` lines (default 800).
- `history` - global command history.
- `lock [--json | --live]`, `lock run -- COMMAND`, `strays [--kill]`, `guard [--install|--remove]`, `kill [--hard] [--project NAME | --all]` - lock status and queue, process hygiene, and stopping this project's commands (another project's only when named).
- `fstrim [PATH...]` - sync and trim filesystems under the lock, through the installed helper.
- `sidecar <uuid>` - sidecar profiler data.
- `fmt` - `cargo fmt` wrapper, locked only when the tree has a policy or interrupted edit to apply or recover.
- Project-specific: the visual commands - see `docs/commands/visual.md`.

## Conventions

- Operator messages go through the invocation's `ConsoleSession` (prefixes, run-log teeing, quiet behavior). See `reference/output.md`. Use `ConsoleSession::warn` for non-fatal bookkeeping failures and `output::format_duration` for human-facing durations.
- `DevError` variants for structured error handling (no `.unwrap()`).
- `cargo_build` refuses to run unless this process holds the brokkr lock.

## Rules

### General rules

- Don't use gremlins! Em-dash, en-dash, strange quotes, whatever - they're all verboten.
- Don't remind the user of the rules. They wrote them, so they know them.
- The user can exempt you from any rule at any time.

### Config contract

**Never break an existing brokkr.toml without asking.** Without explicit user approval, never:

- turn a config that loads today into a load error (retiring a key, a new required table, stricter validation);
- change what an existing key, default, or absent key implies;
- rename or remove a name the config refers to (such as phase names in `skip_phases`).

New keys and tables are fine as long as every existing config behaves identically. When a feature seems to need a break, stop and ask, naming the configs it would affect.

### Older brokkr binaries

Never guard against one running, or caveat a gap only one could open. What one left on disk is ordinary state: sweep it if it's big and nameable by construction. Stored data is a different matter too: `brokkr.toml` (the config contract above) and the stored history in bench.db and history.db keep reading as they do. The typed results.db and sidecar.db are retired: nothing reads them, their history is in the bench store as `legacy-` benches, and the files are yours to archive or delete. The importer that moved it there has been removed; commit `0f16e14c` is the last one that has it, at `examples/legacy_import/`.

### Bash rules

- Never read or write from `/tmp`. All data lives in the project.
- Never run raw `cargo`, `curl`, `pkill`. Use `brokkr`.

### Changes that affect builds

Cargo arguments, child environments, profiles, sweeps and phases can all
change what gets built. A green check can still repeat or delete builds.

- Start builds only through `src/front/`.
- Add a new sweep build to `src/front/configured.rs`, `check --graph` and
  the builds the budget spares.
- Keep changing values out of build inputs. A fingerprint change in the
  same directory makes builds overwrite each other.
- After changing `cargo-front/` or `crates/build-plan/`, run
  `brokkr -C cargo-front check`. Root tests use the installed front end.
  Keep the plan format compatible during installation and with queued
  commands. A change of meaning needs a new format and a rollout plan.
- Run your command, another one, then yours again with nothing changed.
  Check for zero rebuilt units in `brokkr check-history --details` on
  the last run. It doesn't count documentation.

## Document folders

| Folder | Contents | Rule |
|---|---|---|
| `reference/` | How the thing is built and why: architecture, specs, performance records, invariants, protocol contracts | Durable and binding. What it says must be true. |
| `docs/` | How the thing is used: guides, CLI reference, consumer-facing API | Durable and binding. |
| `notes/` | Transient: todos, plans, research, bug reports | No truth guarantee. Nothing durable cites it. |
| `plans/` | Retired | Plans go in `notes/`. |

The dependency direction is one-way: `notes/` may cite `docs/` and `reference/`, never the reverse - not a code comment either, since a comment outlives the note. Root-level convention files (`AGENTS.md`, `README.md`, ...) stay at the root. Avoid citing source line numbers in any of these folders.
