# Shared crates: splitting brokkr into a workspace

Proposal and survey. Nothing here is decided or verified; the survey sections are read-only scout reports of sibling repositories, condensed but kept close to what they found.

## Proposal

brokkr becomes a Cargo workspace. The `brokkr` binary and its helper bins stay in the main package. Two small library crates join it, for sibling projects to depend on:

1. **A sidecar FIFO codec.** Runtime dependency for producers (pbfhogg, elivagar, ratatoskr). Owns framing, names, limits, single-write emission and a producer-reported clock identity. This is what the sidecar FIFO hygiene finding asks for: today pbfhogg's reader and writer, elivagar and ratatoskr each port the grammar by hand and have drifted (separate 64-byte call id, 400-byte sealing name, 512-byte atomic write limit, terminal strings, drop counts; elivagar uses `write_all` with per-OS `O_NONBLOCK` numbers, ratatoskr `writeln!` with no line budget; three different clock origins). Producer sides are filed as pbfhogg#85, elivagar#14 and ratatoskr#5.
2. **A test-scratch crate.** Dev-dependency only. Owns per-test scratch directories, the brokkr test-environment contract (`BROKKR_TEST_BIN_DIR` and the scratch location), and small generic test utilities. Three sibling projects have each built their own; see the survey below.

### Packaging facts

- The crates.io name is `[package] name`; the executable name is `[[bin]] name`. `cargo install <package>` installs the bin under its own name (ripgrep installs `rg`). Each bin target keeps its name through its own `[[bin]]` table.
- AGENTS.md currently says "No workspace"; that line changes with the split.
- Siblings can start on `path` or `git` dependencies; publish once the formats settle. A git dependency on a moving brokkr master is fragile.
- The FIFO wire format needs its own version, separate from crate semver, since brokkr reads old producers indefinitely.
- The codec should have zero or near-zero dependencies and be cfg-light, possibly with a no-op build when measurement is off.

### Recommended shape of the test-scratch crate

- Core guard from pbfhogg (`TestScratch` with `child`, `cell`, `deny_write`, `keep`), plus `HangBound`, `Bell`, and the `refused` / `unwound` assertions.
- Privacy (0700) and per-call naming from broadarrow; `command_in_scratch`, `socket_route` and `workspace_test_binary` as generic helpers. The loopback HTTP mock and doc-contract parsers are generic too.
- The scratch location comes from brokkr through an environment variable brokkr sets for test runs, and cleanup becomes brokkr's job at the run boundary, for `check` and `test` alike. That removes pbfhogg's `script_check` workaround, which `brokkr test` skips.
- `BROKKR_TEST_BIN_DIR` gets one owner. Today brokkr's `src/child_env.rs` (`TEST_BIN_DIR_ENV`) and broadarrow each spell it, with no shared definition.
- Domain fixtures stay in each project.

### Open decisions

- Crate names (they become what other projects depend on).
- Whether brokkr owns the scratch location, or each project's `brokkr.toml` names it.
- Residue policy: delete at the next run boundary, keep for inspection and age-sweep, or both.
- Whether 0700 and the durable-filesystem rule are mandatory or opt-in.
- Whether `HangBound`'s abort-the-whole-binary behaviour belongs in a shared crate; it relies on libtest thread names and may read `<unnamed test thread>` under nextest or a custom runner.
- Whether a source rule banning system temp directories (piners has one) ships with the crate as a brokkr textlint.

### Comparison

| | pbfhogg `test-scratch` | broadarrow `test-scratch` + `test-support` | piners `test-support` |
|---|---|---|---|
| Form | real leaf crate | two crates, coupled to broadarrow internals | not a crate; `#[path]`-included source files |
| Location | `<repo>/data/test-scratch`, no override by design | `<repo>/.scratch`, `BA_SCRATCH_DIR` override | `<repo>/scratch` |
| Naming | random (`tempfile`) | deterministic, 16 `flock` slots per namespace | random (`tempfile`) prefix |
| Cleanup | drop deletes, unwinding keeps; brokkr `script_check` empties before tests and verifies empty after | kept for inspection; abandoned slots age-swept after 24 h | drop deletes the child; a killed test leaks |
| Privacy / durability | none | 0700; refuses tmpfs, ramfs, overlayfs | none |
| Repo root | `CARGO_MANIFEST_DIR/../..`, asserts `[workspace]` | walk up to a `[workspace]` `Cargo.toml` | `CARGO_MANIFEST_DIR` two levels up |

brokkr's own tests use a fourth scheme, `target/test-tmp/run-<id>/`.

## Survey: pbfhogg `crates/test-scratch`

Package `pbfhogg-test-scratch`, lib `pbfhogg_test_scratch`. Files: Cargo.toml, src/lib.rs, bell.rs, hang.rs, refusal.rs.

### Cargo

- Workspace member, `publish = false`, `autotests/autobins/autoexamples/autobenches = false`, workspace lints.
- Dependencies: `tempfile` only. Dev-dependency: `libc`, only for hang.rs's expiry test.
- No features. A deliberate leaf with no dependency on pbfhogg, so feature unification and the lib's `minimal` sweep cannot affect it.
- Consumers use a path-only dev-dependency with no version, which `cargo publish` strips. Dependents: lib, cli, harness, verify, devkit, library, datasets, source-policy, bench.

### API

Scratch (lib.rs):
- `scratch() -> TestScratch` creates a fresh random temp dir in the base with `TempDir::new_in`; panics on failure.
- `TestScratch`:
  - `path()`.
  - `child(name)` returns `path/name` without creating it; asserts exactly one Normal component (`""`, `.`, `..`, `a/b`, absolute and trailing `/` panic). Lexical only; symlinks can still escape.
  - `cell()` creates the next numbered directory (`0`, `1`, ...) from an `AtomicUsize`; never reuses a name; panics if occupied.
  - `path_state(p)` returns `io::Result<Option<FileType>>` via `symlink_metadata`; only NotFound maps to `None`. A free function of the same name duplicates it.
  - `anonymous_file()` returns an unlinked `tempfile_in` file in the scratch.
  - `deny_write(dir)` (unix) removes write bits through an open fd, then probes with a `NamedTempFile`. Denied probe returns `Ok(DenyWrite)`; a succeeding probe (root) returns `Err(reason)` so the test can skip; other errors panic. `DenyWrite` restores the mode on drop through the same fd, so renaming the directory does not break the restore; a failed restore panics, or prints to stderr if already panicking. The path must be inside the scratch.
  - `keep(self) -> PathBuf` disarms cleanup.
- `repository_root() -> &'static Path`: `CARGO_MANIFEST_DIR/../..`, cached in a `OnceLock`, asserts a `[workspace]` line. source-policy loads its corpus from it.
- `locked_memory_lease() -> LockedMemoryLease`: blocking `File::lock()` (flock) on the scratch base directory, to serialize io_uring writers across tests so they do not compete for `RLIMIT_MEMLOCK`. Unbounded wait, not reentrant, released on drop or death, `#[must_use]`. Docs: arm a `HangBound` first, drop the writer before the lease. Needs `File::lock`, stable since Rust 1.89. Only coordinates tests using this crate; flock semantics may differ on network filesystems.

HangBound (hang.rs):
- `HangBound::arm(bound, grace, label)` spawns a watchdog waiting on a channel with `recv_timeout`. Drop cancels and joins; drop panics if the watchdog panicked, unless already unwinding.
- On expiry a reporter thread writes `test <thread name>: <label>: no return within ...` to stderr; the watchdog waits at most `grace`, then `std::process::abort()`. The whole binary dies by design, since a hung thread cannot be joined.
- Declare it first so it drops last. Relies on libtest thread names.
- Comments say test children carry `PR_SET_PDEATHSIG SIGKILL` through `isolate` in `crates/lib/tests/common/process.rs`; the leaf crate cannot reach it, so its own test re-implements the prctl with libc (documented duplication).
- The expiry test re-executes `current_exe()` with `env_clear()` and `PBFHOGG_HANG_BOUND_PROBE`. The tests use `std::os::unix` ungated, so they do not compile off unix.

Bell (bell.rs):
- `Mutex<u64>` plus `Condvar`. `Bell::new()` is const; `Default` too.
- `ring()` increments (wrapping) and `notify_all`.
- `wait(deadline, cond) -> bool` snapshots the count, evaluates the condition without the lock, sleeps only while the count is unchanged, so rings are not lost; false at the deadline; ignores poisoning.

Refusal (refusal.rs):
- `refused(result, needle) -> E` asserts `Err` whose `Display` contains a non-empty needle.
- `unwound(catch_unwind_result, needle) -> String` asserts a panic whose `String` or `&str` payload contains the needle.
- Both `#[track_caller]`; documented for crates whose errors are text only.

### Location and cleanup

- Base: `<workspace>/data/test-scratch`, created once per process. `data/` may be a symlink to another drive, but the base must be a real directory (scripts/test_tree.py enforces this).
- Children are random tempfile names (`.tmpXXXXXX`): no slot registry, no sweeper, a binary never deletes what it did not create.
- Normal drop calls `TempDir::close()` and panics on failure; drop while unwinding keeps the tree; `keep()` keeps it.
- Residue is cleaned at the run boundary by `scripts/test_tree.py`, two brokkr `[[script_check]]` entries in `brokkr.d/lints.toml`: `clear-and-snapshot` before the test phase (restores owner rwx so read-only leftovers can be removed) and `verify` after a green test phase (fails if the base is not empty). Skipped when the test phase fails, and `brokkr test` runs no script checks at all.
- A passing test that keeps a tree, or catches an unwind that kept one, must remove it itself.

### Environment

- Location fixed from compile-time `CARGO_MANIFEST_DIR`; no env override, and the docs say "Do not add one". No `CARGO_TARGET_DIR`, cwd or HOME at runtime.
- Must stay exactly two levels below a `[workspace]` root. A binary from a moved or read-only checkout still writes into the tree it was compiled in.
- brokkr coupling lives outside the crate: test_tree.py and `brokkr.d/lints.toml`, plus source-policy rules (`wait-deliberate:`, `loop-ends:`, `fixture-time:`, no `std::env::temp_dir`, thread handles must not be discarded, the probe env var spelled as a literal).
- Pbfhogg-specific mentions to generalize: test layouts, the library fault plan's bell protocol, the io_uring writer, the refusal module's crate list.

### Usage

- Every workspace test crate depends on it; no other `TempDir::new`, `tempfile::tempdir` or `env::temp_dir` in Rust sources except a string fixture in source-policy's rule test.
- `HangBound::arm` in dozens of tests (lib roundtrip and fault_uring_writer, cli, verify process, library verify, lib uring_writer unit tests) and in `crates/cli/src/signals.rs` (not checked for `cfg(test)`).
- `locked_memory_lease` always paired right after a `HangBound` (roundtrip, fault_uring_writer, cli_sort, cli_apply_changes, cli_output_guard, uring_writer, dedupe).
- `scratch()` directly in harness synthetic.rs; wrapped as `marker_fifo()` in harness test_scratch.rs (makes a FIFO in scratch); per-crate wrappers such as `crate::common::test_scratch()`.

### Notes

- Project-agnostic core: `scratch`, `TestScratch`, `repository_root`, refusal helpers. Pbfhogg-specific: `locked_memory_lease`, the Bell doc, the refusal crate list.
- `cell()` can panic on counter exhaustion (irrelevant in practice).
- No bug found in `deny_write`: the guard exists before the probe, so a probe panic still restores the mode.

## Survey: broadarrow `crates/test-scratch`

Package `broadarrow-test-scratch`. Files: Cargo.toml, src/lib.rs (about 1070 lines with unit tests), src/limits.rs.

### Purpose and dependencies

- Dev-only, `publish = false`, Unix-only leaf. Private project-local scratch, plus a harness env reader, a repo-root finder and a durable-filesystem assertion.
- Deliberately not a feature on `file-lock` (feature unification would leak helpers to every consumer) and not part of `broadarrow-test-support` (which drags in run-prep, piners and the session graph).
- One dependency: `broadarrow-file-lock` (path), for `PRIVATE_DIR_MODE`, `private_mode_is_closed`, `BaVolatileFilesystem`, `BaFileLock`, `try_acquire`, `preflight_lock_filesystem`, `path_filesystem_magic`. `file-lock` has a dev-dependency back on test-scratch; this works only because the edge is dev-only.
- Source-level coupling without a Cargo edge: `#[path]` include of `../../build-stamp/src/manifest.rs` and `include_str!("../../build-stamp/stamp_inputs.toml")` to learn `default_scratch_directory` (".scratch"); panics if malformed or not assigned exactly once. This blocks publishing or moving the crate alone.
- brokkr.toml dependency rules: `test-scratch-is-a-leaf` (normal and build edges only to `file-lock`) and `test-scratch-never-ships` (normal and build edges only from mock-worker, run-prep through its optional `test-support` feature, and test-support). Dev edges from account-config, file-lock, journal, logging, build-stamp, operator-file, daemon-protocol, venue-clients.

### API

- `SCRATCH_DIR_ENV = "BA_SCRATCH_DIR"`; `EXPECTED_VENUE_ADAPTERS_ENV = "BA_SWEEP_EXPECTED_VENUE_ADAPTERS"`.
- `harness_env(name) -> Result<Option<String>, String>`: missing or empty is unset; refuses non-UTF-8 and surrounding whitespace. A local reimplementation of broadarrow_core's env policy, kept below core.
- `expected_venue_adapter_set()`: must be set; `none` is empty; comma-separated trimmed names; refuses empties, duplicates and mixing `none`. Unrelated to scratch; lives here only because it is a reachable leaf.
- `scratch_base_request()`: `BA_SCRATCH_DIR` must be absolute (panics otherwise); default `<repository_root>/.scratch`.
- `repository_root()`: walks up from compile-time `CARGO_MANIFEST_DIR` to the first `Cargo.toml` with a `[workspace]` line, canonicalized; panics if none.
- `scratch_base()`: once per process via `OnceLock`; `create_dir_all`, canonicalize, then sweep abandoned scratch; panics naming `BA_SCRATCH_DIR` as the fix. No durability check here.
- `claim_scratch_path(path, name)`: in-process registry keyed by resolved path; panics on a name claimed twice or two names mapping to one path.
- `claimed_private_test_scratch(namespace, name)`: main entry. `<base>/<namespace>/<slot>/<name>`; namespace and name single normal components, not reserved, namespace not starting with `~`; takes a slot, claims, recreates.
- `namespace_slot(namespace) -> u32`: first free of 16 via `flock` on `<base>/.namespace-locks/<ns>/<n>`, held in a static map until exit (a crash frees it). A sequential rerun gets slot 0 and reuses the same trees. Panics if all 16 are held.
- `register_scratch_root(namespace, slot, root)`: empty marker at `<base>/.namespace-roots/<ns>/<slot>/<leaf>`; root must be a direct child of the base.
- `flat_scratch_root_name(binary, slot, name)`: `~` plus 12 hex digits of `DefaultHasher` masked to 48 bits; for socket-path-budgeted roots. Not stable across Rust releases; documented as harmless (roots stop being reused and get swept).
- `recreate_private_test_dir(path)`: removes an existing leaf without following links, creates it 0700, reads the mode back to assert privacy.
- `assert_test_scratch_durable_disk(path)`: Linux only; `preflight_lock_filesystem` plus filesystem magic; panics on tmpfs, ramfs, overlayfs or lock-refusing filesystems. Deliberately separate from privacy: imposing it everywhere made unit tests panic on overlayfs and RAM-backed CI. Only fixtures standing in for durable daemon or worker state call it.

### Location and cleanup

- Default `<workspace>/.scratch`, gitignored, excluded from the build-stamp recipe, outside `target/`, so `CARGO_TARGET_DIR` and `cargo clean` neither move nor remove it. `BA_SCRATCH_DIR` overrides (absolute, UTF-8, unpadded; a symlinked base is canonicalized).
- Layout: locks `.scratch/.namespace-locks/<ns>/<slot>`; trees `.scratch/<ns>/<slot>/<name>`; flat roots `.scratch/~<12hex>`; index `.scratch/.namespace-roots/<ns>/<slot>/<~hex>`.
- A name is cleared and recreated on each claim. Nothing is deleted at test end, deliberately, so failures can be inspected; only the runner knows the verdict.
- On the first `scratch_base()` per process a sweep walks the lock dirs; for each acquirable slot lock it removes the slot tree if the slot directory's mtime is at least 24 h old. Registered flat roots: aged ones removed, empty ones removed at once, index records for vanished roots dropped. Empty namespace, index and record dirs removed; unknown entries left; trees under a former base never touched.
- The age check uses the slot directory's mtime, not recursive content (safe under the slot lock). The sweep panics on most I/O errors, so a stray permission problem in `.scratch` can fail every run at init.

### Environment

- Reads `BA_SCRATCH_DIR` and `BA_SWEEP_EXPECTED_VENUE_ADAPTERS` via `harness_env`; no `CARGO_TARGET_DIR`, HOME or cwd. A relative override is refused because it would resolve against each test binary's crate cwd.
- Compile-time `CARGO_MANIFEST_DIR`: the checkout cannot move after the build.
- brokkr ties without a runtime dependency: dependency rules and textlints (`test-scratch-directory-spelled-once` forbids the literal `BA_SCRATCH_DIR` outside the crate; the venue-adapter variable may only be spelled here and in `scripts/_brokkr_config.py`); exemptions from the print-macro and byte-unit lints; gate scripts such as `scripts/source_identity.py` read `stamp_inputs.toml`.

### Usage

- `claimed_private_test_scratch` in logging, journal, file-lock claims, and about 18 uses in build-stamp.
- `harness_env` in mock-worker.
- Convention: namespace is the crate or binary name, name the test or fixture; names unique per process, so repeated fixtures need per-call names.

## Survey: broadarrow `crates/test-support`

Package `broadarrow-test-support`, `publish = false`. Files: lib.rs (about 1740 lines), limits.rs, loopback_http.rs, doc_contract.rs. The "heavy" fixture tier.

### Scratch and process helpers

- `scratch_root(name) -> PathBuf`: cleared, 0700, project-local, claimed exclusively per process; a second claim panics.
- `scratch_root_per_call(label)`: names `"{label}~{thread-name}~{seq}"`, counter keyed by label and libtest thread name, so parallel tests never collide. By far the most used helper. Unnamed threads fall back to "unnamed-test-thread".
- `command_in_scratch(program, label) -> Command`: cwd is a fresh per-call scratch. The only sanctioned way to start a test child: `clippy.toml` denies `Command::new` elsewhere, and this function carries an `#[expect(disallowed_methods)]`. Convert to tokio with `tokio::process::Command::from`.
- `socket_route(path)`: for a path under the scratch base, returns an equivalent `/proc/<pid>/fd/<fd>` route to get under the `sun_path` limit. Holds a directory fd for the process lifetime; Linux only; the owning test must outlive children using the route.
- `Scratch { new, runtime, state, runtime_socket }`: sibling `<root>/r` (runtime, short procfs route) and `<root>/s` (state, physical, durable filesystem asserted), both 0700; `runtime_socket` validates with broadarrow_core's `check_unix_socket_path`.
- `workspace_test_binary(name)`: resolves a binary in `BROKKR_TEST_BIN_DIR` (read via `harness_env`). Panics if the name is not one component, the variable is missing, empty or relative, or the file is absent or not regular. Never guesses from `current_exe` or the target dir; proves existence, not freshness. The only code coupling to brokkr. brokkr sets it in `src/child_env.rs` and `build_purpose/environment.rs` to `<target>/debug` or `<target>/release`; broadarrow's `workspace-test-binary-directory-spelled-once` textlint allows the name only in test-support.
- Private slot scheme: `scratch_base()` wraps test-scratch's and adds a once-per-process durability proof; namespace key `CARGO_PKG_NAME/<exe stem without the -<hex> hash>`, hashed to 12 hex; lowest free of 16 advisory slots for the whole process; `build_scratch_root` creates the flat root, claims, registers and recreates it. A 17th concurrent process of one binary panics. The 48-byte `TEST_SOCKET_LEAF_BUDGET` assumes the fixed 12-hex width.

### Generic modules

- `loopback_http`: `LoopbackHttpExchange::raw`, `::get_json(path, status, body)`, `.delay_response_by`, `.capture_request`; `LoopbackHttpMock::start(exchanges, read_timeout, request_cap)` returns address, captured-request receiver and server handle. Binds `127.0.0.1:0`, one connection per scripted exchange in order, non-blocking accept with a 10 s deadline and 5 ms poll, reads headers and content-length body, asserts GET, HTTP/1.1 and path (an expected path with `?` may match a `&...` suffix), sleeps the delay, writes the raw response. Plain std threads, no tokio. Failures panic on the server thread and surface only on join; malformed content-length panics; POST must use `raw` without a path check.
- `doc_contract`: `marked_region` (exactly one region between exact markers), `marked_regions` (all; panics on unmatched, reversed, nested, empty or equal markers), `backticked_two_column_rows` (parses `` | `name` | `value` | `` rows into a map; panics on malformed rows and duplicates). std only.

### Domain fixtures (not reusable)

Fed-session and piners fixtures: `fixture_session_data_root`, `committed_policy_json_fixture`, `declare_fixture_instrument`, `fixture_source*`, mincontract injectors (two near-duplicate implementations), `ba_timeframe`, `bucket_grid`, `lane_grid_pair`, `base_feed`, a five-wrapper `fed_session_from_source*` ladder each with `too_many_arguments`, `fed_config_from_*`, `open_fixture_fed_session`, `seat_config_on_venue_feed`, `fixture_deployment_date` (fixed 2026-01-01), `examples_dir` and `docs_dir`. `limits` holds fixture constants and a generated frontmatter block. Re-exports from daemon-protocol and run-prep. Some doc comments are misattached.

### Dependencies and usage

- Depends on anyhow, jiff, serde_json, piners-exec, piners-pipeline, piners-market, broadarrow-core, daemon-protocol and run-prep (each with `test-support`), and test-scratch; dev-dependency on file-lock. The only crate enabling run-prep's `test-support` feature. Linux only.
- Roughly 60% domain fixtures, 25% generic scratch plumbing; the generic parts are tied to broadarrow-core (`check_unix_socket_path`, `panic_scope::guarded_catch`) and, through test-scratch, to file-lock and build-stamp files.
- About 12 crates dev-depend on it (bridge, run-prep, worker, mock-worker, venue-clients, worker-plane, telemetry, daemon, ba, daemon-client, web-bridge); journal deliberately does not.
- Usage: `scratch_root_per_call` throughout daemon, ba and run-prep; `command_in_scratch` for `CARGO_BIN_EXE_ba` and daemon tests; `workspace_test_binary("ba-mock-worker")` and `("ba-daemon")` across daemon integration tests; `Scratch::new` in supervisor and instance-lock race tests; `socket_route` in daemon; the HTTP mock in venue-clients; doc contract in web-bridge.

## Survey: piners `crates/test-support`

Not a crate: no Cargo.toml, no lib.rs. Eight `.rs` files each consumer pulls in with `#[path = "../../test-support/<file>.rs"] mod ...;`. Every item `pub(crate)`, AGPL-3.0-only headers. Each includer compiles its own copy, so unused items carry `#[allow(dead_code)]` and test-binary dead code goes unchecked.

### Generic files

- `scratch.rs`: `Scratch(tempfile::TempDir)` newtype hiding `TempDir` so tests cannot reach constructors that default to the system temp dir; `path()`, `AsRef<Path>`, removes on drop. `directory(prefix)` creates a unique child of `<CARGO_MANIFEST_DIR>/../../scratch` (gitignored) via `tempfile::Builder::prefix(..).tempdir_in(..)`; asserts the prefix is one file-name component (rejects `/`, `\`, leading `..`; an empty prefix is allowed and harmless). Only the child is removed; the shared `scratch/` parent persists; a killed test leaks its child. Its tests live in piners-exec (siblings independent, direct children of `scratch/`, removed on drop, `../escape-` panics), because a test in the shared file would run once per includer.
- `workspace.rs`: `root()` is `CARGO_MANIFEST_DIR.ancestors().nth(2)`; re-exported as `workspace_root`; used to read `DEVIATIONS.md` and `corpus/feeds/...`.
- Included in roughly 30 places (`src/lib.rs` under `cfg(test)`, `tests/all.rs`, `tests/common/mod.rs`). Includers declare `tempfile` themselves (seen in piners-exec and piners-cli).

### Domain files

`declared_timing.rs`, `function_values.rs` (hand-patched IR for function-typed values and dynamic callees; tied to IR internals), `magnifier.rs`, `runner_bars.rs`, `slice_ledger.rs` (calls `crate::no_cache()`, which the includer must define, unchecked), `symbol_identity.rs`. Each included by two or three crates.

### Enforcement

- `crates/piners-harness/tests/no_system_temp_in_tests.rs` scans Git-visible Rust files and approved scripts for `tempfile`, `TempDir`, `tempdir(`, `mktemp` and `/tmp/`, allowing only `crates/test-support/scratch.rs` and `tools/corpus/src/testing.rs`. The second is a deliberate copy, because the corpus tool's isolation rule forbids source from outside `tools/corpus`.
- A brokkr-related gate: Cargo runs unit tests with the crate directory as cwd, so a hand-rolled `.brokkr` path lands in `crates/<crate>/.brokkr` where nothing cleans it; three helpers did this, one growing to several gigabytes. The literal `".brokkr` is banned outside an owners list (bench aggregate, synthesize and vortex_mode; piners-cli tests common; `tools/corpus/src/root.rs` using `.brokkr/piners/corpus`).
- A related gate forbids `DataConfig::from_env` over an empty environment, which resolves to cwd-relative `./.piners/data`; tests use `DataConfig::without_cache()` or `DataConfig::new` over a scratch dir.

### Notes

- Only `scratch.rs` and `workspace.rs` are worth lifting, parameterized on root depth and scratch location; the temp-ban test is a useful companion if it names the shared helper.
- Unrelated name collisions: `piners_exec::execution_test_support` and `piners_exec::remedy::test_support`, and a piners-exec `test-support` Cargo feature.

## Cross-cutting observations

- Three projects independently decided test data must stay inside the project, and each picked a different directory, naming scheme and cleanup owner.
- Every scheme anchors on compile-time `CARGO_MANIFEST_DIR`; none follows a moved checkout.
- Two of three rely on brokkr behaviour (pbfhogg's run-boundary script checks; broadarrow's `BROKKR_TEST_BIN_DIR`), and piners guards against a brokkr-shaped failure (stray `.brokkr` dirs under crate cwds). brokkr is already part of the contract without owning it.
- Generic pieces nobody shares yet: pbfhogg's `HangBound`, `Bell`, refusal assertions and `deny_write`; broadarrow's `command_in_scratch`, `socket_route`, HTTP mock and doc-contract parsers; piners' temp-dir ban.
- None of the surveyed crates touch sidecar markers or FIFOs, except pbfhogg's harness wrapping `scratch()` as `marker_fifo()`.
