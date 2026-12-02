# TODO

## Baseline: `brokkr check` on nautilus_trader (2026-07-22)

The largest `[[check]]` config in use, recorded verbatim as the reference
point for work on the check pipeline. 820-line `brokkr.toml`, 36
`[[textlint]]` rules, 3 sweeps, 8m11s wall.

```
[build]   toolchain disabled: rust-toolchain.toml moved aside
[run]     zero gremlins!
[run]     style: ok
[run]     header: ok
[run]     textlint: ok
[run]     manifest: ok
[run]     script-check docs-conventions: ok
[run]     cargo metadata --format-version 1 --no-deps (dependency rules)
[run]     dependency rules: ok (3 rule(s), 45 workspace package(s))
[run]     cargo clippy --keep-going --all-targets --message-format=json -- --cap-lints=warn
[run]     cargo clippy --keep-going --all-targets --message-format=json -p nautilus-core -p nautilus-model -p nautilus-common -p nautilus-persistence --features ffi -- --cap-lints=warn
[run]     cargo clippy --keep-going --all-targets --message-format=json -p nautilus-common -p nautilus-live --features live -- --cap-lints=warn
[run]     cargo test --workspace --exclude nautilus-pyo3 --exclude nautilus-cli --tests -- --skip serial_tests:: --skip logging::macros:: --skip test_data_client_stale_quote_recovery_heals_without_reconnect --skip test_quote_tick --skip test_trade_tick_query --skip test_bar_query --skip test_duplicate_table_registration --skip test_register_object_store_from_uri_local_file --skip test_data_any_ --skip test_bar_roundtrip --skip test_trade_tick_roundtrip --skip test_mark_price_update_roundtrip --skip test_index_price_update_roundtrip --skip test_twap_calculates_size_schedule_with_remainder -Z unstable-options --format json (sweep: default)
[test]    test binaries built in 105.6s; running tests (parallel)
[warn]    cargo test: 0 errors, 1 warnings
[warn]      warning the following packages contain code that will be rejected by a future version of Rust: redis v1.4.1
[run]     cargo test -p nautilus-core -p nautilus-model -p nautilus-common -p nautilus-persistence --features ffi --tests -- --skip serial_tests:: --skip logging::macros:: --skip test_data_client_stale_quote_recovery_heals_without_reconnect --skip test_quote_tick --skip test_trade_tick_query --skip test_bar_query --skip test_duplicate_table_registration --skip test_register_object_store_from_uri_local_file --skip test_data_any_ --skip test_bar_roundtrip --skip test_trade_tick_roundtrip --skip test_mark_price_update_roundtrip --skip test_index_price_update_roundtrip --skip test_twap_calculates_size_schedule_with_remainder -Z unstable-options --format json (sweep: ffi)
[test]    test binaries built in 16.8s; running tests (parallel)
[run]     cargo test -p nautilus-common -p nautilus-live --features live --tests -- --skip serial_tests:: --skip logging::macros:: --skip test_data_client_stale_quote_recovery_heals_without_reconnect --skip test_quote_tick --skip test_trade_tick_query --skip test_bar_query --skip test_duplicate_table_registration --skip test_register_object_store_from_uri_local_file --skip test_data_any_ --skip test_bar_roundtrip --skip test_trade_tick_roundtrip --skip test_mark_price_update_roundtrip --skip test_index_price_update_roundtrip --skip test_twap_calculates_size_schedule_with_remainder -Z unstable-options --format json (sweep: live)
[test]    test binaries built in 9.2s; running tests (parallel)
[result]  check passed in 8m11s
```

## Decisions waiting on the user (2026-11-29)

Raised by the hygiene spar loop. Each needs a ruling before its work can move.

1. **Committing notes-only fixes.** The bugs entry about a queue hygiene line
   saying waiter records are read to EOF is a stale line in
   `notes/hygiene-process.md` and nothing else, so fixing it alone makes a
   pure-markdown commit. Ruling wanted: may it ride in some other item's commit
   (one implementer handed two items), or wait for a related code change?
2. **Relative `HOME` across directories.** The residue of the HOME entry in
   `notes/hygiene-host.md`: two invocations with the same relative `HOME` from
   different directories resolve different lock, queue, history and user-config
   paths. Refusing or anchoring a relative `HOME` changes where state lives for
   setups that load today (config contract). The loop's recommendation: keep it
   as is and record that at the code site.
3. **Symlinked `.brokkr`.** Commit e5a83703 made brokkr refuse a symlink
   anywhere from the checkout's `.brokkr` down, the root included, steering a
   relocation to a bind mount instead. No doc promised the linked layout
   worked. Ruling wanted: accept the refusal, or does some setup rely on a
   linked `.brokkr` or store?

## Maybe: should a focused `brokkr test` skip package-pinned sweeps by default? (2026-10-08)

Ruled "maybe" 2026-10-28: not now, revisit if the cost keeps coming up.

Reported from broadarrow once focused runs stopped paying a cargo invocation per
harness: a focused daemon test still pays a second full build (about 35s) for
its `feature_unification = "package"` install-shape sweep, now most of the run's
wall time. The rebuild is correct - that sweep exists to test that build shape.
Skipping it by default would make a focused run silently cover fewer shapes than
`check` does, so this is a policy question, not a fix. Today `--sweep LABEL`
already narrows a run to one sweep.

## `for_brokkr_test`'s `untargeted` slice is positional and fails open (2026-11-05)

`PhaseSelection::for_brokkr_test` takes `untargeted: &[bool]` aligned by index
with the sweeps, read as `untargeted.get(i).unwrap_or(false)`: a slice shorter
than the sweep list silently admits the sweeps past its end, running them with
no selector (every harness). The one production caller builds it from the same
vector, so nothing is wrong today, but the shape lets a future caller get it
wrong without an error. The profile-conflict exclusion added beside it was
deliberately made a per-sweep closure instead; `untargeted` could become one
too, or a length mismatch could refuse construction.

## Structural debt (last audited 2026-04-17.)

The high-impact items have been worked off. What's listed below is
either speculative, subjective, or low-ROI and has been left
deliberately.

### Low ROI - not worth doing yet

#### Harness builder methods split across types
`BenchHarness::with_cargo_features` / `with_brokkr_args` / `with_measure_mode`
vs `BenchContext::with_request` (which wraps two of them). Different
abstraction levels - `with_request` is a convenience for `MeasureRequest`
callers; removing it would add boilerplate to every measured-command
dispatch.

### Speculative - wait for the trigger

#### v12→v13 `DELETE FROM run_kv WHERE key IN (...)` list
30 hardcoded meta key names. The TODO suggested generating from a
code-level list, but historic migrations are frozen - changing code
would not affect v12 databases, so the list has to stay literal.
Future migrations can add their own DELETE statements as needed.

#### Migration tests copy `V3_SCHEMA` verbatim
If a schema change ever lands that modifies v3-era columns (extremely
unlikely - v3 is pre-brokkr-v1), the copy would need updating. Not
worth the indirection until that happens.

#### Cumulative migration tests force cascade updates
Each new migration test runs the full chain from `V3_SCHEMA`, so adding
a v16 forces edits to the `migrate_v3_to_v4` and `migrate_v11_to_v12`
test assertions. Per-migration tests that start at the precise prior
version would fix this but require redesigning `tests::test_db` to
accept a starting schema version.

## Punted

## Won't fix

### `brokkr run` releasing the lock while its program runs
Ruled no 2026-10-28. `run` keeps the global lock through the program's whole
run: it serializes against benchmarks, keeps `brokkr lock`/`kill` tracking and
the `disable_toolchain` window, and protects `--commit` worktree artifacts.
A long-lived server is `brokkr serve`'s job instead (brokkr#186).

### A bare `check` naming `--gate` when `gate_profile` is set
Ruled no 2026-10-28. A nag on the high-frequency loop path teaches people to
stop reading output, and the failure it prevents is a documentation error,
which the project's own docs fix.

### Inconsistent path-to-string conversion
Paths are not all UTF-8: a checkout, scratch or dataset path can hold any bytes. `.display().to_string()` is lossy, which is right for operator text, and a lossy string is also stored on purpose where it is a label nothing compares across invocations (the bench runner's build checkout). Where a recorded path string is compared, the conversion refuses a non-UTF-8 path instead (`to_str`, as page-cache preparation does). The conversions are spread across many files and a blanket cleanup would not change which of the two each site needs, so it is not worth the churn; a new site picks by whether its string is compared.

### Hand-rolled UUID via `/dev/urandom`
10 correct lines in `src/db.rs`. Not worth adding the `uuid` crate as a dependency.

### `#[allow(clippy::too_many_arguments)]` proliferation
Functions genuinely need many parameters. `BenchContext` and `HarnessContext` cover the common cases; remaining allows are the pragmatic choice.

### `Project::Other` `Box::leak`
`config.rs`: `Project::Other(Box::leak(...))` leaks the project name
string once at startup. Removing the leak requires dropping the `Copy`
derive on `Project` (or switching to a `'static` interner), both of
which cascade through every `fn foo(project: Project)` signature for
no runtime benefit - `Project` is constructed exactly once per process.

### `test` and `list` are generic top-level names
These only work for litehtml/sluggrs but are natural names users might
try in any project. The project-gating error message now includes the
current project and the expected one, which is good enough; renaming
would churn every litehtml/sluggrs invocation in CI and docs.

---

## Backlog

### Bind `LockLayout` to its validated directory (2026-12-02)

`brokkr_lock::layout` takes a `LockLayout` and a separately passed directory,
documented as having to come from that layout. Binding them as one opened
handle would make a mismatched directory unrepresentable. No caller mismatches
them today; this is API hardening.

### Publish the sibling-facing crates once a sibling depends on them (2026-12-02)

`brokkr-marker-fifo` and `brokkr-test-scratch` are `publish = false`; siblings
take them by path or git dependency, which is fragile against a moving master.
Publishing needs crate names and a release cadence. A published crate can
depend only on published crates, so each stays dependency-free of internal
brokkr crates. The marker FIFO's wire version is separate from crate semver.

### `clean --cargo` layouts no current selector reaches (2026-12-02)

`clean --cargo` runs one `cargo clean -p` pass per profile (selected, dev,
release, custom `[profile]` tables) and target (default, sweep triples).
Still unreached: a profile removed since the build, one defined only by
`CARGO_PROFILE_*` variables and not selected, a triple neither a sweep nor
`build.target` names, and the native layout while `build.target` selects
another (`--target host-tuple` selects a triple directory, not the native
one). Cargo offers no selector for these; directory names cannot be mapped
back to profiles. A dormant user-wide profile table Cargo cannot resolve
in this workspace now fails `clean --cargo`, since telling that from a
failed removal would mean parsing Cargo's stderr.

### The parallel-lane timing store is never pruned (2026-11-21)

`.brokkr/parallel-timings.toml` keeps every binary key and entry it has
ever recorded; nothing removes ones that no longer exist. piners' copy
still holds `runner-features`, `vm-features` and old per-file keys. The
only cost is growth. Surfaced while working the parallel-lane tail.

### The nextest lane inherits nextest-runner's cargo config loader (2026-11-20)

`src/check_cmd/nextest_lane/engine_config.rs` hands the cargo config chain to nextest-runner
as explicit files, and nextest-runner's own loader differs from cargo's: it
canonicalizes every file, so a `relative = true` `[env]` value or a relative
runner in a symlinked `.cargo/config.toml` anchors under the link's target, and
it requires `value` in each file's `[env]` table, so a valid entry cargo merges
from two files (one setting only `force`) fails lane assembly. Projecting the
merged env into the generated file was refused (the engine still parses the
originals, the runner is not covered, and it would reorder sweep-versus-config
precedence). The fix is an input boundary in nextest-runner for a resolved
environment and runner.

### Cargo config consumers: residues after the per-key merge (2026-11-20)

Laterals from the config-snapshot spar, each unverified against a failing case:

- `[env]` values are `String`s (`display()`), so a relative value anchored
  under a non-UTF-8 path is corrupted; launch paths should carry `OsString`.
- Cargo refuses `[env]` entries for `CARGO_HOME`, `RUSTUP_HOME` and
  `RUSTUP_TOOLCHAIN`; the direct lane applies them.
- `TargetFlags::live` reports a live target layer when one selector proves a
  nonempty contribution, even if `resolve_target_flags` found an incompatible
  string/array merge for another selector Cargo would match. The complete
  flag list remains undecided.
- A relative `HOME` is joined to the cwd for the cargo home; the `home` crate
  leaves `HOME/.cargo` relative, which changes the definition path cargo
  reports for a relative `[env]` value.
- A config sink whose key a file sets as a string is refused; an env route
  (`CARGO_BUILD_RUSTFLAGS` appends to a string value) would place the flags
  instead, given a per-triple proof that the build key is the live one.

### A serve's cleanup after its supervisor dies is best effort (2026-11-15)

`src/serve.rs` retires a generation whose supervisor is gone once a `/proc`
scan for `BROKKR_SERVE` carriers comes back empty. Enumeration is not atomic:
a carrier that forks and exits while the scan passes it can leave its child
unseen, and a process that drops the variable, turns undumpable or leaves the
namespace is invisible by construction. While the supervisor runs, exclusion
is strict; this gap is only for a supervisor that was SIGKILLed or exited with
escapees. Wanted where cgroup v2 delegation exists (the condition
`src/lock/cgroup.rs` already tests): a per-generation `brokkr-serve-<token>`
group the supervisor puts the server in, `cgroup.events` `populated 0` as the
quiescence proof and `cgroup.kill` as the reconcile, keeping the scan as the
fallback on undelegated login scopes. Sparred during brokkr#186 and left out
of that landing as an opportunistic upgrade.

### A results param filter cannot tell collections apart by comma (2026-11-09)

`src/bench/store/list.rs` matches a param filter against the run's keys
joined with `,`, so a collection `["a,b", "c"]` and `["a", "b,c"]` match the
same filter. Rare until `split = false` made comma-bearing values ordinary;
scalar values still match exactly. The results tables and compare
explanations join collection keys with `,` too, so they display the two
identically. Pairing is unaffected (it compares the JSON arrays). Wanted: an
exact collection selector, additive, and quoted keys in collection displays.

### `brokkr env` never lists a dataset's snapshot files (2026-11-04)

`src/datasets/status.rs` inventories each dataset's primary `pbf`, `osc`,
`pmtiles` and `polygon` entries and its plain `path`, never
`snapshot.<key>.pbf` or `.osc`, so a snapshot file is never shown as
verified, mismatched or missing, though typed commands and script-bench
params (through `snapshot.base` and named snapshots) read and verify them.
Found while building slice 6's resolved view.

### Untested paths in the library harness and FIFO work (2026-10-29)

Each part below is tested, its whole path is not:

- `brokkr library --bench`, `--hotpath` and `--alloc` have no end-to-end test
  through a real `BenchHarness` (lock, git state, results.db); measured
  verification, row building, `insert_group`, the sidecar round trip and the
  compare note are tested apart. For a library against CLI measurement that
  also leaves untested the CLI sidecar session's storage through `measure`,
  the stop when a passing run directory could not be removed (both
  trajectories stored first), and the comparison printed after the rows.
- Nothing asserts that describe mode runs without `BROKKR_MARKER_FIFO` and
  `BROKKR_HARNESS_ARTEFACT_DIR`; it rests on the shared constant and runner.
- The `[pbfhogg.library]` claim and its tables are tested on parsed tables,
  never through `include` composition.
- The sidecar FIFO namespace has no test of a sweep interleaved with a
  creator between `mkfifo` and its reader, or of the startup shedding of inherited run variables through the
  production `main`.

### A library refusal counterpart proves a status, not a reason (2026-10-29)

Since pbfhogg d2d8836a a usage error exits 64, which no refusal may
declare, and exit 2 is a failure or refusal at run time; but not which
one, and a typo that still parses (a wrong input path) exits 2 too. A
machine-readable error kind from the pbfhogg CLI would close that
(compared with the call document's `outcome.kind`); pbfhogg designs it if
a scenario turns out to need the distinction. Comparing stderr text was
rejected as brittle.

### Install: a destination parent outside the home has no durable anchor (2026-10-29)

`atomic_write` now has an atomic and a durable tier, and the install
registry, the lease store and destinations inside the home sync their whole
directory chain from the home on every write. A copy destination outside the
home still syncs only the parents the current call creates (`resolve` in
`src/install_step/mod.rs`): a parent made by an install that died before its
sync is never synced by a retry, and a crash that then loses it leaves a
journaled install that recovery refuses (recorded parent gone), blocking the
destination by hand. `run.md` states it. A fix needs an anchor outside the
home that brokkr can justify - perhaps the nearest ancestor that existed
before any install (recorded in the journal), or syncing up to the mount
point of the destination's filesystem.

### Bench `.lua` files are outside the gremlins scan (2026-11-04)

The gremlins phase scans a fixed extension set (`SCANNED_EXTENSIONS` in
`src/globs.rs`: rs, toml, md, sh, py, js, yaml and friends) plus a project's
`[gremlins] include` globs. An inline bench `script` is scanned as part of
its `.toml`, but a `script_file` is a `.lua` file and is not, unless the
project lists it. Whether `lua` joins the built-in set (it would also start
scanning every Lua file in dellingr's and ratatoskr's trees) is undecided.
Found while landing the script-bench schema.

### The launch lease store is missing from brokkr env's store list (2026-11-04)

Found while landing the script-bench resource protocol. `~/.brokkr/launch-leases/`
(`reservations::store::Store::user`) is per-user state that now holds
script-bench iterations and children, but it is not among
`health.rs`'s user stores, so `brokkr env` neither sizes it nor names its
remedy, and its path is built in `store.rs` rather than through
`user_dirs`. Its leases are small; the private and iteration directories
they name live elsewhere and are not counted either.

### The hotpath report parser accepts what it half understands (2026-11-04)

Found while landing `brokkr results` over the bench store, whose
`record.hotpath` goes through the same parser as typed rows.
`db::hotpath_data_from_json` returns a profile when any of
`functions_timing`, `functions_alloc` or `threads` is present, and inside
them keeps function entries with an empty name or missing metrics rather
than refusing them, so a report from a changed hotpath version renders as
whatever was recognized, with no note that part was dropped. Typed rows
store only the parsed form, so what was dropped is gone; a bench record
keeps the raw value. A strict reader (refuse or flag unknown shapes) would
serve the capture path, the library profile reader and the results view
alike.

### A script bench's dirty mark sees a script_file edit but not an inline one (2026-11-05)

Found while declaring the first real benches. `Attempt::document` marks a
run dirty by `TreeState::for_measurement`, which exempts `brokkr.toml` and
included config files, so an edited inline `script` leaves the run clean
while the same edit in a `script_file` `.lua` marks it dirty; the script's
bytes are stored with the run either way. Exempting script files was
sparred and refused: nothing stops a project's build from reading the same
file (`include_str!`, a build script), and an unused bench could name a
build input. The asymmetry stays a convention; a fix would need a declared
bench-only file set the build is proved not to read.

The same exemption reaches the build (2026-11-05, found landing the check
after the build): the dirty state is now read before and after an arm's
build, but `brokkr.toml`, its included config files (lockfiles and toolchain
files aside) and `.md` files are exempt
from both readings, so a build that embeds one of them (`include_str!` of a
config, a build script reading it) can embed an edit while the run stays
clean, and the stored config holds the contents loaded at invocation start,
not what the build read.

### A `--commit` arm's worktree furnish reads the cached live-root metadata (2026-11-11)

A script bench's target resolution reads cargo metadata fresh per arm, but
`worktree::furnish` still calls the cached `build::project_info` of the live
root when the slot has no target link. If that query fails in the first
arm (a spawn or resource failure), the link is never made and every later
`--commit` arm meets the same cached failure at worktree setup. Narrow: only
a fresh slot whose first furnish fails. A fix would read fresh there too, or
stop caching spawn failures in `metadata::load`.

### `cargo::metadata::load` holds its cache mutex across the subprocess (2026-11-11)

Every `load` caller, whatever its key, waits behind a running `cargo
metadata`. Harmless while callers are sequential; a per-key slot would let
distinct queries run concurrently.


### The sidecar views print no direct test output (2026-11-05)

Every `print_*` in `src/sidecar_fmt.rs` writes stdout itself, so no test
asserts a rendered table or JSONL record; the bench views were checked by
hand against stored runs and the typed ones byte for byte against the
installed binary. A writer parameter (or String-returning renderers) would
let the bench-specific fields (`end_us`, `duration_us`, null readings,
`call_sink`, sample `run`) be pinned.

### A stop during bench-store retries is untested (2026-11-04)

Found while landing the remote client. `bench::publication::Admission`
ends retries when `shutdown::should_unwind()` turns true, before a pause,
during it and after it, but no test drives that: the flag is process-global,
so a unit test setting it would stop every concurrent test's retries too.
An injectable stop probe on `Admission` (the production one reading
`shutdown`) would let the latch tests cover "a stop leaves one attempt and
keeps the latch". Since 2026-11-05 the runner's end-to-end tests
(`src/bench/runner/run_tests.rs`) raise a guard-scoped stop from a loopback
server under `test_scratch::process_global_lock` and see it cleared when the
run's guard drops; a server that answers 503 and requests the stop on the
first attempt would drive this through the real client without a probe.

### Cargo build-directory pin has path limits in worktrees (2026-11-05)

A `--commit` build pins `CARGO_TARGET_DIR` and, where Cargo can represent
the path, `CARGO_BUILD_BUILD_DIR` to the worktree's isolated target directory.
Cargo treats braces in the build directory as template syntax and requires
UTF-8 for the template and Cargo home. When the build-directory pin cannot
be set, Cargo chooses its build directory, which may be shared with the live
checkout. Callers that discover artifacts through Cargo's JSON metadata
also require the target path itself to be UTF-8.

### A worktree checkout key names the path as spelled (2026-11-02)

Found while keying sidecar backups per project root (brokkr bz 102).
`checkout_dirs_at` in `src/worktree.rs` hashes the canonical git root and
uses `checkout_name` on the supplied spelling for the readable stem, so a checkout reached through a
symlink (`/alias/main` leading to `/real/pbfhogg`) gets `main-<hash>` one way
and `pbfhogg-<hash>` the other: two worktree directories, two record
prefixes, and a `clean --worktrees` from one spelling that does not see the
other's slots. Taking the name from the canonical path fixes it, at the cost
of re-keying any existing slot whose two spellings differ. The sidecar backup
key deliberately does not share this function.

### Inter-suite gap on the unisolated serial path

When harness isolation cannot be installed (a configured host runner or
rustdoc, a non-host target, forwarded `--config`/`--target`), the serial lane
runs every harness on one shared stream. It already drops `--no-fail-fast`
there, so a crash cannot bill the next harness, but `TestTracker`'s
no-progress clock still runs after a `suite/ok` (`executing` never resets): more
than 20s between one suite's summary and the next suite's start - rustdoc
compiling doctests under `[test] doctests = true` - is killed as
`NO_COMPLETION`. The isolated path fixes it with process boundaries; the shared
stream has none, and scoping the clock to an open suite reopens the
lost-start-record escape (a live test printing a forged `suite/ok`).

### `--regex` for anchors / alternation (separate from `--grep`)

`--grep` is now repeatable with AND semantics (`--grep apply-changes
--grep zstd:1 --grep uring`), which covers the 90% case of narrowing by
stacking tokens. What it still can't do: alternation (`zstd:[1-3]`) and
anchors (`^pbfhogg`).

Upgrade path (when someone actually needs it): add a separate `--regex
PATTERN` flag that uses `REGEXP` instead of `LIKE`. Register a REGEXP
scalar function on the rusqlite connection via
`Connection::create_scalar_function` using the `regex` crate (new dep,
not in-tree). Keep the two flags distinct so `--grep` never has to
escape regex metachars - `+` in `+direct-io` / `+uring` variant
suffixes stays literal.

### Counter diffs in `brokkr sidecar --compare`
Include counter values at matching phase boundaries in the comparison table. Currently `--compare` only shows duration, peak anon, disk read and avg cores.

### Captured env: filter flag short form
`brokkr results --env PBFHOGG_USE_NEW_PATH=1` works. Since the only
project-defined prefix in current use is `PBFHOGG_`, supporting a bare
`--env USE_NEW_PATH=1` that auto-resolves against the single common
prefix in `capture_env` would be nice. Low priority; the full name is
always accepted.

### Sidecar: result+sidecar persistence is not atomic

The benchmark result row is committed to results.db first, then the whole sidecar session goes to sidecar.db in one transaction (`SidecarDb::store_session`). Two databases cannot share a transaction, so if the sidecar store fails after the result is committed, results.db holds a row whose session sidecar.db lacks entirely. Not catastrophic, and `record` returns the error. Script benches do not have the gap: the bench store holds a run and its evidence in one file and one transaction.

A library measurement already orders the other way (trajectories and the
session metadata first, the results group last, which publishes), so its
rows never name a sidecar session that is missing; the ordinary `record`
path is unchanged.

### Credential scrub drops an arm qualifier (2026-10-29)

`migrate_v24_to_v25` rewrites a row's `arm_key` from its redacted argv
alone when redaction changed the argv, so a qualified row
(`["qualified-v1", base, qualifier]`) whose argv held a credential would
lose its qualifier and pair as unqualified. No qualified row predates v25
(qualifiers came after it), so nothing is affected today; a future scrub of
stored argv must refold the qualifier. Found while landing library rows,
whose identity rides in the qualifier.

### Make default binary configurable per-project in brokkr.toml

A build with a package but no `--bin` (a harness without `binary`) takes the package's sole bin or the one named like the package, and refuses otherwise (`executable_artifact::package_bin`). This should be configurable in `brokkr.toml` (e.g. a `default_bin` field per project) so projects with multiple binaries can declare which one brokkr should run by default.

### `Worktree` has no `Drop` impl

If the process panics or is killed during a `--commit` benchmark, its
checkout can remain in a slot under `~/.brokkr/worktrees`. A cut interrupted
before admission leaves a `.brokkr-cutting` marker, so `complete_at` refuses
to reuse that slot as complete. `Worktree::create` treats it as stale and
checks for uncommitted work and active serve pins before replacement.

### Hung-script diagnostics on ceiling-kill (ratatoskr orchestration)

When a ratatoskr orchestration command (`sync-smoke`, `sync-bench`,
`service-test`, `service-suite`) hits its per-script `ceiling`, the
captured runner SIGKILLs the harness child and reports `ceiling=<dur>`
- and that's all. `brokkr check`'s `test_runner::capture_hung_test`
(`src/test_runner.rs:520`) does considerably more: snapshots
`/proc/<pid>/wchan`, `/proc/<pid>/stack`, walks the cargo process group
to enumerate descendants, and emits a structured `TestHung` JSON event
with the offending test name + elapsed + PIDs.

Mirror that for the ratatoskr ceiling-kill path: before the deadline
branch's `child.kill()`, snapshot wchan/stack for the harness PID and
its descendants and write them under the artefacts dir (alongside
`binary-stdout.log`). Cheap, brokkr-only, no upstream changes needed.
~1 day. Open this when the next ratatoskr soak hangs in the wild and
the artefacts dir gives us nothing to chase.

### Per-test watchdog inside ratatoskr lua scripts (upstream)

`brokkr check`'s 20s watchdog in `src/test_runner.rs:21` is per-libtest-
test, not per-binary: libtest emits `test X started` markers, the
watchdog resets the budget on each, and a single hung test is named
explicitly. Ratatoskr's ceiling is per-script, so a 10-test lua script
hanging on test 3 of 10 fails as the whole script with no clue which
test stalled.

Equivalent for ratatoskr would need the lua harness on the ratatoskr
side to emit `BROKKR_TEST_BEGIN <name>` / `BROKKR_TEST_END` markers on
stderr (or a sidechannel FIFO matching the marker FIFO already used by
`measure`). Brokkr's orchestrator would then run a watchdog thread
that resets its per-test budget on each marker. Requires changes in
ratatoskr itself; track here so we don't lose the design when an
upstream PR slot opens up.

### Sidecar `/proc` profiling for `service-test` / `service-suite`

Brokkr's sidecar samples `/proc/<pid>/{stat,io,status}` at 100ms for measured
commands. The ratatoskr service-test runs spawn a child the same way but go
through `run_captured_with_env_and_deadline` instead of `harness::run_external`,
so the sidecar never attaches. Wiring it in would give per-run RSS / IO / state
samples next to `binary-stdout.log` for soak diagnosis. Explicitly deferred in
the original harness plan ("step 12, not required for v1"). Low priority until a
soak failure actually needs it.

### `--mem` systemd-run wrapping

Pre-rewrite elivagar invocations had `--mem 8G` support via systemd-run
for per-run memory caps. Nothing equivalent survives. Could be promoted
to a project-agnostic option (e.g. on `brokkr run` or a script bench's
program launch) so any measured command can cap child RSS.

### Supervised replay of an existing executable

The removed `passthrough --no-build` was the one ad hoc way to run an
already-built binary under the brokkr lock, child registration and
`brokkr kill` handling, terminal attached, exit code forwarded, without
rebuilding (which can erase a suspect binary) or writing a bench. Its
host-layout guess could not say who built the bytes. If the workflow is
wanted, take an explicit executable path instead of inferring one.

---

## History command enhancements

### Capture brokkr's own output
All brokkr output goes through `output::*` helpers (`build_msg`, `bench_msg`, `error`, etc.). Add a tee layer that copies prefixed lines into a global buffer, flushed to a nullable `output TEXT` column at end of invocation. Cap at 64KB. Does NOT cover passthrough subprocess output (`brokkr run`) which uses `Stdio::inherit()` - capturing that would require piped tee threads and changes live output UX. Schema v2 migration alongside `error_tail`.

### Capture stderr tail on failure
On non-zero exit, capture the last 4KB of stderr into a nullable `error_tail TEXT` column. Requires schema v2 migration. Only stored on failure - success path stays lightweight. The `history <id>` detail view would display it, and `brokkr history --failed` could show a one-line preview.

### `--json` output
Useful for scripting (jq, dashboards, CI analysis) instead of only human-formatted lines.

### `--from-last-success` / `--failed` + `--rerun <id>`
Fast recovery loop: find last failed command and re-execute it exactly.

### `--sort slow|recent` and `--top-slowest N`
Makes performance triage easier without external tooling.

---

## CLI

### Help output lacks section headers
With 55+ top-level commands, `--help` is a wall of text. `display_order` groups by project but there are no visual separators. Clap's `next_help_heading` could inject section headers like "Visual Testing Commands:", "Litehtml Commands:", etc.

---

## CLI sync backlog

### `BenchConfig::external_build` and `arm_qualifier` have no producer left

With elivagar's typed commands gone, every `BenchConfig` sets both to `None`
(mogwai, sluggrs hotpath, ratatoskr sync). They and the
recording path's handling of them could go; the stored `cargo_profile`
values `java`/`cmake` and qualified arm keys must keep reading either way.

### `dataset` column is derived from the filename, not stored

`brokkr results`' `dataset` column is the first dash-separated component of
`input_file` - `europe-20260301-seq4714-with-indexdata.osm.pbf` renders as
`europe`. It is a display heuristic and collapses distinct datasets that share
a first component (a hypothetical `europe-west` also displays as `europe`).
Harmless for filtering, because `--dataset` substring-matches the full
`input_file` column rather than the rendered short name, and the detail view
(`brokkr results <uuid>`) shows the full filename.

The proper fix is a stored dataset identity written at result time instead of
one parsed back out of a filename - the same never-parse-a-constructed-name
rule `brokkr clean` follows. Needs a schema column plus a backfill decision for
historical rows, which is why it has stayed a display heuristic. README.md used
to point here for "the proper fix" without this entry existing; the pointer is
gone (a durable doc must not cite `notes/`), so the context lives here now.

---

## Tiered check: what is left

Carried here 2026-08-25 when `TIERED-CHECK.md` was deleted. That document
was a plan, and its plan is discharged: the committed core landed and
nautilus's gate certifies `complete` over 29,128 pairs with zero orphans
(2026-07-22). The mechanisms it proposed are now documented where they are
used - config semantics in `docs/brokkr.toml.md` (`[test]` profiles,
`[[quarantine]]`), runtime behaviour in `docs/commands/check.md`, and the
per-mechanism reasoning at its own code site. What follows is the part that
had no other home: the open items, and one design that was never built.

`scripts/smoke-certifies.sh` exercises every landed mechanism end-to-end
against a generated two-package workspace; run it after any change in this
area.

### The ledger reports counts, not membership

`[[quarantine]]` entries are audited for staleness and counted, but the
audit prints how many pairs an entry absorbs, never which. Per-entry counts
catch an entry that *grows*; they cannot catch one that was always too wide,
or one whose members belong to a different issue, because both look like a
stable, explainable number.

Three real defects walked through that gap on nautilus (2026-07-22), all
found by a human narrowing patterns by hand, none catchable mechanically:

- `test_quote_tick` was suppressing a B50 test under a B41 reason - it
  absorbed capnp's `test_quote_tick_roundtrip`, whose four siblings are B50
  entries. Narrowing B41 would have silently un-skipped a test that still
  needed suppressing. This is the substring-growth hazard, except it grew
  across *issues*.
- `test_data_any_` was over-broad by intent, not by accident. Its count was
  an innocent 12, matching exactly the 12 tests intended - but only 5 carried
  the `Price`/`Quantity` raws the reason cited. The other 7 now run and pass.
  The lesson, worth keeping verbatim: **an explainable count is necessary but
  not sufficient; the reason has to apply to every member too.**
- The B50 reason text was simply wrong twice (no proptest in either file;
  four of five patterns are capnp, not SBE).

The cheap instrument is to print the pairs an entry absorbs, not just how
many - a flag on the audit, or per-entry pair lists in `--json`. Then "does
the reason apply to every member?" becomes a question a reviewer can answer.
Not yet designed: price it against the two-mechanisms-one-question smell
first, and note that the honest version may be a *review* affordance rather
than a gate mechanism, since neither miscategorisation is mechanically
detectable.

### Two mechanisms that were priced and not committed

Do not build either speculatively - they were costed as options, not
commitments.

- **Conditional sweeps** (`when = "manual"` plus `--with`): re-evaluate
  against how often a heavy sweep is actually invoked deliberately.
- **Slow-test budget**, reusing the quarantine shape: re-evaluate against the
  cost of its baseline store.

A third, **`scope = "changed"`**, is shelved on measurement rather than
pending: the 2026-07-22 numbers showed manual `-p` already reaches loop speed
(23-32s), so inferring the scope would buy convenience, not capability.

### `requires`: healthy tests with host preconditions (designed, not built)

The one open build item, and the only design in the deleted document that was
never implemented. Two instances forced it - pbfhogg's over-watchdog tests
and nautilus's `redis::msgbus::serial_tests::` - and both break the ledger
the same way: `[[quarantine]]` demands an `issue`, and these have no bug to
close. An `issue` that can never close turns a countdown into a graveyard,
which is the one thing that ledger exists not to be.

```toml
# What the host can offer. Beside `features`, in the existing
# per-hostname table - no new mechanism, no new file.
[plantasjen]
provides = ["redis"]

# What a pair needs. Same matcher as [[quarantine]]: substring
# `pattern`, optional `package`.
[[requires]]
pattern = "redis::msgbus::"
capability = "redis"
reason = "needs a live Redis on 127.0.0.1:6379"
```

**Declared, never probed.** The tempting design is a probe (`command =
"redis-cli ping"`, or a typed TCP connect). Rejected for three reasons that
compound: a probe is a second execution surface in a phase whose whole safety
argument is that enumeration executes no test code; a probe can itself hang,
which is precisely the failure being fixed; and the other motivating case
cannot be probed at all - "this host is fast enough not to trip the watchdog"
has no ping. A declaration covers both with one mechanism.

The lie case is the better failure *direction*: a host that claims `redis`
without running one gets the tests **executed** rather than silently removed.
A probe that wrongly reports "absent" is the invisible-coverage-loss the whole
design exists to prevent, and no amount of hang is worse than a hole you
cannot see.

**But the self-correction has a precondition, and neither live customer meets
it.** Declarations self-correct on first use *when the capability fails fast*.
B51's Redis tests do not: `create_redis_connection` builds a
`ConnectionManagerConfig` with retries and exponential backoff, so with
nothing listening each test blocks past the 20s per-test watchdog - 37 hangs
recorded before the first run was killed, ~28 minutes of watchdog for the full
set. pbfhogg's case is the same shape one axis over. So the honest statement
of the property is: **when the capability fails fast, a wrong declaration
self-corrects on first use; when it fails slow, the per-test watchdog is the
only backstop and the cost is watchdog x matching pairs.** Both current
customers are the slow kind. That is a documented limitation, not a footnote -
and it means `[[requires]]` does **not** retire an upstream fail-fast fix. A
bounded connect timeout or `#[ignore]` upstream is what makes a *declaring*
host with a dead Redis fail loudly. Build the two in parallel; neither gates
the other.

**Unmet requirements are never part of the certified floor.** Otherwise
`complete` becomes host-dependent and two greens on the same tree from two
machines stop being comparable. Pairs carrying a `requires` entry are outside
the floor: present capability means they run and a failure fails the run;
absent capability means an accounted omission, reported per entry and counted
as `unmet` in the trailer and the `--json` `coverage` object. Counted in
**pairs**, on the same axis as `run` / `quarantined` / `ignored` / `orphaned` -
not entries, not names, because name-level accounting is exactly what
certifies over holes.

It deliberately does not promote those pairs into the claim on a host that
*does* provide the capability. Tempting (CI always has Redis), but a floor
that grows with the host is the same incomparability. The honest CI-grade
statement is not a fourth verdict word: it is `complete` **plus** `unmet: 0`,
both of which the JSON already carries. No knob to fail on unmet - `certifies`
is the claim spine, and a second place to tighten the claim is the
two-mechanisms smell.

**Hostname keying alone cannot express the CI case.** CI runner hostnames are
typically ephemeral and per-run, so the one host that genuinely always has the
capability is the one that cannot declare it in a `[<hostname>]` table. The
escape hatch is `BROKKR_PROVIDES=redis,postgres`, unioned with the host
table's list - no new concept, no probe, and CI capability is a property of
the *run* rather than of a checked-in file.

**Why a separate table rather than a `[[quarantine]]` variant:** the matcher
is identical but the staleness rule *inverts*, which forces a separate code
path anyway. A quarantine entry matching zero non-run pairs is stale and fails
the check. A `requires` entry matching zero non-run pairs is the **healthy**
case - the host provides the capability and every pair ran. Two rules reading
the same field with opposite polarity do not belong in one table. The
confirming tell: a `[[quarantine]]` without `issue` is meaningless, and a
`[[requires]]` with one is too.

**The typo check survives the inversion - keep it.** Two predicates are easy
to conflate here. *Zero non-run matches* is polarity-inverted and correctly
excluded. *Zero matches in the universe at all* is a misspelled pattern - dead
config on every host, host-independent - and stays a load-time error exactly
as for `[[quarantine]]`. Without it a typo'd `[[requires]]` is
indistinguishable from a satisfied one on a providing host: an entry that
looks healthy because its number is explainable, which is the failure mode
that cost the three hand-found ledger defects above.

**A pair matching both tables is a load-time error.** Not a precedence rule: a
pair that is simultaneously "environmentally unavailable" and "broken, tracked
by issue B-n" is a modelling confusion, and picking a winner papers over it.
Erroring also forces a migration to be a *move* rather than an addition, which
is the correct shape.

**Implementation shape**, inherited whole from package-qualified skips: unmet
pairs are filtered out of the lane's ran-set, not expressed as cargo
selection. A name-only pattern can go through libtest's `--skip`; a
package-qualified one needs per-test invocation and therefore
`isolation = "process"`, with the same collision guard (a name matching in
both a provided and an unprovided package errors rather than half-obeys). It
composes with `#[ignore]` rather than competing: a pair may legitimately be
both, the accounting already counts ignored pairs separately, and it should
report `unmet` first as the more specific fact.
