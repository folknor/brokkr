# Shared crates: splitting brokkr into a workspace

Proposal and survey. Nothing here is decided or verified; the survey sections are read-only scout reports of sibling repositories, condensed but kept close to what they found.

## Proposal

brokkr becomes a Cargo workspace. The `brokkr` binary and its helper bins stay in the main package. Two small library crates join it, for sibling projects to depend on:

1. **A sidecar FIFO codec.** Landed as `brokkr-marker-fifo` (`crates/marker-fifo/`, `publish = false`, std only): wire version 1 frozen by a fingerprinted corpus, the legacy decoder brokkr's sidecar now calls, a canonical encoder, single-write `emit`, and `%!` reserved as the only extension channel. Residue: publishing (name and release once a sibling depends on it); a producer-reported clock identity, which needs an extension-line design and a reader that consumes it (which clock and zero, fallbacks, which records it covers, descendants sharing the FIFO); and producer transport (environment lookup, nonblocking FIFO open with a type check, a boot-clock origin), which stays each producer's. Producer adoption is pbfhogg#85, elivagar#14 and ratatoskr#5; nidhogg rides pbfhogg's writer.
2. **A test-scratch crate.** Landed as `brokkr-test-scratch` (`crates/test-scratch/`, `publish = false`, std and libc, a dev-dependency of the root package, bench-store and fs-regular, and usable by siblings through path or git): one allocator replacing brokkr's three (the binary's `run-TOKEN` plus lock file, the results server's own, the bench-store wire test's unswept pid directories). Made sibling-usable by the user's ruling that the crate exists for siblings to depend on, sparred with a codex reviewer: the location had been read from the allocator's own manifest directory, which for a path dependency is brokkr's checkout and for a git one Cargo's checkout cache. Each consumer crate now declares its owner with `declare!(VIS NAME, root = "REL")`, capturing its own `CARGO_MANIFEST_DIR` and spelling its project root; there are no free functions. Rejected: discovering the root by walking up to the nearest `[workspace]` manifest (wrong under `package.workspace` and `exclude`); a per-project location parameter (the base stays `.brokkr/test-scratch` in every project, so brokkr and its gates can name it once; pbfhogg's symlinked `data/` and broadarrow's `BA_SCRATCH_DIR` are adoption costs, not supported placements); free functions anchored on runtime `CARGO_MANIFEST_DIR` (absent when a binary runs directly). Owners resolving to one base share its run and names through one process registry, held only to find or add a base and by the exit callback, never across a claim. Retention is process-scoped, no `keep`: a kept tree needs a second residue protocol outside the sweep's ownership with its own deletion rule. Earlier, sparred over four shapes for brokkr alone: one published allocator for every sibling's policies (rejected then for overriding pbfhogg's unwind retention, broadarrow's age sweep and durable-disk rule and piners' drop cleanup; the sibling ruling above now settles those as adoption costs); the internal allocator (landed); it plus brokkr#152's exported scratch root cleared at run start (rejected: the brokkr lock bounds brokkr invocations, not direct test binaries or fixture subprocesses, so a run-start clear cannot know they are done; brokkr#152 stays closed on that reason); fixing only the wire test (rejected: crash reclamation stays split three ways). The open decisions, settled for brokkr: the allocator owns the location (`.brokkr/test-scratch` at the declared root; no variable, no `brokkr.toml` key; moved out of `target/test-tmp` so a custom cargo profile of that name cannot share it, rather than reserving the name; a symlinked `.brokkr` or base is refused; the old base is not swept, since a matching name under a cargo target root is no proof of ownership); a 0700 `run-TOKEN` root per test process whose only liveness record is a flock on the directory itself, removed at ordinary exit while still leased, and after an abrupt exit swept by the next claim under a base flock that spans sweep, create and lease, which touches only well-formed unleased run directories; no borrower lease for subprocesses (a scratch path is its test's, and a dead owner's fixture has no test left to pass); 0700 mandatory, no durable-disk rule; `HangBound` not taken (the runner's fixed per-test watchdog owns hangs); system temp directories banned by the `no-system-temp` textlints over `src/`, `crates/` and `build.rs`. Residue: sibling adoption, filed per project in bz (what each loses: pbfhogg its unwind and `keep` retention and its `data/` placement, broadarrow its inspection retention, override and durable-disk check, piners its per-test drop); the generic helpers of "Sibling-facing shape" below; `BROKKR_TEST_BIN_DIR` keeps its brokkr owner in `brokkr-child-env`, while broadarrow spells its own.
3. **Untangling brokkr's own `include!` splices.** The split is also the moment to replace textual inclusion with real modules, library crates or both. See below.

### Internal untangling

brokkr pulls source in with `include!` for two unrelated reasons, and the workspace split addresses both.

**Shared source between compilation units.** brokkr is one package with no library target, so its other compilation units cannot `use` the main bin's modules. Each recompiled the files it needed from `src/`, by `#[path]` module declarations or by `include!`; the entries below say what is still mounted. Every such unit compiles its own copy, so a shared file must build in every context that includes it, with that context's dependencies.

- **`brokkr-rustc-guard`** (`src/bin/rustc_guard/main.rs`): no `#[path]` mount; workspace crates only (step 15).
- **`brokkr-results-server`** (`src/bin/results_server/main.rs`): no `#[path]` mount; workspace crates only (step 14).
- **`brokkr-fstrim`** (`src/bin/fstrim_helper.rs`): `fstrim_wire.rs` by `#[path]`. The helper is meant to be self-contained, so this one shared file is its whole wire contract with the main bin.
- **`build.rs`**: git provenance from the `brokkr-provenance` build-dependency (step 14); civil date, pipe reading, the launch protocol, companion targets, the helper lint, and `launch/helper_main.rs` by `#[path]`. `launch/protocol.rs` in turn declares `sha256.rs` by `#[path]`. The launch helper itself is compiled by `build.rs`, not as a cargo target.

In a workspace, the shared clusters become internal library crates the units depend on: a lock crate (probe, protocol, tokens, layout, HOME rules; step 10), the bench store (step 13), small leaf crates for paths, provenance, the build stamp, regular-file opens and the server's policies (step 14), and for the child environment catalogue, descriptor inheritance and rustc's option arity (step 15). A build script cannot depend on a workspace library without making it a build-dependency, so `build.rs`'s set is its own question. Crates the guard depends on must stay small and dependency-light, since it runs as a rustc wrapper on every compile, and `brokkr-fstrim` must stay self-contained.

**Module splitting inside one crate.** `src/check_cmd.rs` and `src/config.rs` split one large module across many files with `include!`, so the files share one namespace: any file sees every other file's items and imports, dependencies between them are invisible, names collide (`nextest_disposition` exists to dodge `coverage`'s `classify`), and rustfmt reaches them only through never-compiled `#[cfg(false)] #[path]` aliases. Every fragment of both is now a real module (steps 2 to 6); `check_cmd`'s head doc states the rule: a file becomes a module when it owns its invariants behind a small interface, and stays spliced when it is one implementation spread across files. The plan is to audit every remaining fragment in both files against that rule, convert those that pass, and for those that fail decide whether the fragment set should be redesigned into real modules rather than left spliced. The end state is no `include!` used for module splitting; each conversion deletes its rustfmt alias, which the `fmt_cmd` guard test enforces.

Open questions for this part:

- Which internal crates the shared bin source becomes (all workspace-private, `publish = false`; see the candidate shape).

Decided: `check_cmd` and `config` stay modules of the `brokkr` package. Sparred with a codex reviewer over four shapes: both as crates (rejected: production edges run both ways - `config::check` reads `check_cmd::Phase` and `profile`'s resolver, `cargo_env` re-exports `Phase` and is named by config, `test_cmd` names `check_cmd` about 170 times, `build_purpose` and `check_cmd` call each other - and both lean on `output`, `DevError`, `profile` and `test_runner`, so the crate would be the binary minus `main`); `config` alone (rejected: it reaches check, profile, bench, datasets, visual, textlint and cargo_env, so the fence falls in the wrong place); a lib plus thin bin (rejected: enforces nothing between the two); an execution-free declaration crate of config schema plus profile declarations (rejected for now: the declaration-layer bugs in history - a parallel entry dropping `test_threads = 1`, unchecked `extends` references, colliding lane labels - would all have compiled inside such a crate; none was execution code leaking into validation). No second compilation unit or sibling project consumes either module; pbfhogg and elivagar track config by fixture. Reopen when something needs to build or validate a declaration layer independently. The one back edge from `check_cmd` into `test_cmd`, preparation calling the focused run's `harness = false` classifier, is gone: the classifier is `check_cmd::harness`, beside `TestBinary`.

Order, decided: the module conversions land before the workspace split, so the split moves already-bounded modules. The bin-shared source is not untangled separately first; extracting it into crates is the split itself.

### Plan: first ten steps

Each step is one or more commits on master, `brokkr check` green after each. Steps 1 to 7 stand alone even if the split stalls.

1. **Audit `check_cmd`'s fragments.** Classify every `include!`d file in `src/check_cmd.rs` against its head-doc rule: convert to a module, keep as one implementation spread across files, or redesign. Record the classification in this note under the step. No code change.

   **Result (done).** Sparred to consensus with a codex reviewer. `scripts/splice_graph.py src/check_cmd.rs --prod` prints the cross-fragment item graph it rests on (text matching over top-level items, so it has false edges: `continuation`'s `Prepared` is `Inventory::Prepared`, and `console.report_errors` is a method, not `member_check`'s fn).

   Ground rules the audit found:
   - The head doc overstates the cost of conversion. A child module sees every private item and field of its ancestors, so a converted file reads the spliced remainder through `super::` with no widening; visibility is needed only where the parent or siblings use the child's items. The flip side: a conversion that compiles proves nothing about ownership. The head doc's wording should be fixed when step 7 rewrites it.
   - No fragment is "keep spliced" as an end state. Each is either convert as-is (its job is sound; named imports, visibility and moving its tests to it are part of the conversion) or redesign first (the file boundary itself is wrong).

   | Fragment | Verdict | Why, and the boundary it should get |
   |---|---|---|
   | `phase_type` | Convert | Pure leaf: phase identity, ceilings, `PhaseFailure`. |
   | `clippy_cmd` | Convert | Command adapter over the diagnostics pipeline. |
   | `diagnostics` | Convert | Coherent clippy/rustdoc pipeline. Make `TestAllowPlacement` (built by `prepare`) an explicit input. |
   | `concurrency` | Convert | Target-dir scheduling and background scripts. Have `resolve_serial_builds` return the decision and reason instead of taking a `Narrator`. |
   | `member_check` | Convert | Owns its phase; `report_errors` is private to it. Better after `run_check_cargo` moves out of `phase`. |
   | `isolate` | Convert | One entry (`run_isolated_sweep`). Its final narrow input waits on the prepared-lane contract. Its `BTreeMap` import carries a stale comment (`binary_timings` is a module with its own import); the import actually feeds `prepare`, `coverage` and `nextest_lane` through the shared namespace. |
   | `parallel` | Convert | One entry (`run_parallel_sweep`); same input caveat as `isolate`. |
   | `direct_runtime` | Convert | Owns the launch envelope. Move `binaries`' `binary_list` beside it in the same step, which breaks the `binaries` to `DirectRuntime` back edge. |
   | `check_plan` | Redesign | The planner is split: about 19 planning helpers (`announce_*`, `profile_claim`, `resolve_gate_profile`, `prose_only_skips`, `verify_doc_only_rules`, `reject_*_complete`, `active_sweeps_resolved`) live in `phase.rs` and are used only here. Absorb them. `announce_feature_drops` is also used by `test_cmd`, so feature-drop narration needs an explicit home. |
   | `phase` | Redesign | Becomes command orchestration only. Planner helpers go to the planner, `run_check_cargo` (used by `binaries`, `nextest_lane`, `member_check`, `test_execution`) to a shared cargo-invocation home with its phase attribution and runtime-budget recording, `run_sequential_resolutions` to the test driver. |
   | `test_phase` | Redesign | The test driver: lane dispatch, fail-fast accounting, run/refuse/supersede a prepared lane. Takes `run_sequential_resolutions`, which must keep running remaining package resolutions after a red package while the phase stops at a red lane. |
   | `test_execution` | Redesign | Four things: selection argv (`cargo_selection_args`, `CargoSelectionPurpose`) and doctest/explicit-target predicates, which belong with the selection contract; `describe_sweep` presentation; `build_packages` support builds and fingerprint (also used by `test_cmd`); the serial lane, which keeps `BuildVerifier` (it decides stream completion and supersession before releasing the gate). |
   | `test_execution_tests` | Redesign | Not `test_execution`'s tests: its big `mod tests` covers activation, selection's forwarded args, diagnostics, `build_purpose::environment` and `describe_sweep`. Distribute to owners as each module lands; the serial shim, stdout, observe and build-gate suites follow the serial lane. Step 3 below is wrong as written. |
   | `prepare` | Redesign | 2900 production lines mixing lane env and target resolution (also used by `test_cmd`), `DocFacts` (used by the planner), snapshot/`Digests`/`DriftCheck`, the policy universe, the prepared-lane types, listing and the profile builder. Extract target/env resolution and doc facts. Keep build, snapshot, listing and acceptance under one sequencing owner (snapshot before listing, recheck before accepting, hash after all resolutions build). Make the prepared-lane contract concrete before further splits: today `PreparedLane` is read and written by preparation, every lane and coverage. |
   | `nextest_lane` | Redesign | `prepare` calls its build and `assemble_nextest_lane`, which writes into the generic lane record that execution reads back. The adapter should return its engine test list, binary-ID map and inventory evidence; preparation accepts it; the driver hands the accepted payload back for execution. |
   | `coverage` | Redesign | Cycle with `prepare` (`prepare_policy_universes` calls back through `Preparer::universe`; `build_universe` calls `shape_enumeration_args`). Universe enumeration goes to preparation; coverage keeps the evidence ledger and the post-run classifier over the persisted plan. Unjudged lanes must stay unknown. |
   | `binaries` | Redesign | Separate cargo artifact facts (one decoder for test binaries and the build-script runtime index, shared by nextest, the serial gate and `test_cmd`) from launching a listing (goes beside `direct_runtime`). `is_feature_unification_refusal` has callers here and in `member_check`; it belongs with shared cargo failure interpretation. |
   | `watchdog` | Redesign | Not a leaf. `CheckRun` is the per-run context: phase clock, `RunJournal`, grouped report, rustdoc notice dedupe. `phase.rs` has its own `impl CheckRun` over private clock methods, and the converted `accounting/journal.rs`, `report` and `continuation` reach into it. Extract the clock as one state machine (the single atomic ordering of phase changes, expiry and verdict sealing is the invariant) and give the active run operations for phase entry and exit, sealing and journal open/close/append. Keep arming, worker lifetime, kill and backstop together; the marker writer stays independent of blocked console output. |
   | `report` | Redesign | Owns grouped report state, its poison handling and `RunScope` behind its own operations; rustdoc notice tracking goes to the run context; sweep announcements and cargo command lines do not need the grouped report. |
   | `continuation` | Redesign | Report construction and rendering move under `accounting`; `reconcile_run` becomes accounting's replay entry; `close_run_journal` goes to the run lifecycle. |

   Prerequisites, settled before what depends on them: the run lifecycle (before `report`, `continuation`, `watchdog`) and the prepared-lane contract (before `nextest_lane`, `coverage`, `test_phase`, and the final inputs of `isolate` and `parallel`). Moving selection predicates to the selection contract also frees `accounting/plan.rs`, which today imports `lane_kind`, `lane_selects_only_doctests`, `TestBinary`, `selector_kind_of` and `serial_has_explicit_targets` from the splice. Other edges the graph misses: `conventions` calls the grouped report, `reporter` imports `phase_sweep_tag`, and `src/policy.rs` reads macro-generated policy tables from five splices.

   Consequences for the steps below: step 2's leaves are `phase_type`, `clippy_cmd`, `diagnostics`, `concurrency`, `member_check`, `isolate`, `parallel` and `direct_runtime` (with `binary_list`); `watchdog` and `continuation` are not leaves. Step 3 becomes "move tests to their owners as modules land". Step 4's cluster gains `test_execution`, `binaries`, `watchdog`, `report`, `continuation` and `coverage`. `test_cmd` consumes deadlines, target resolution, artifact decoding, support fingerprints, direct runtime and accounting through `check_cmd`, one reason the crate question above was decided for modules.
2. **Convert the easy leaves.** The fragments step 1 marks as clean leaves (likely candidates: `watchdog`, `concurrency`, `diagnostics`, `isolate`, `continuation`), one commit each, each deleting its `#[cfg(false)]` rustfmt alias.

   **Result (done).** Sparred to consensus with a codex reviewer, then landed as one commit: the tree could not be built while step 6's config rewrite was half done, so the eight conversions were made together and verified together rather than bisectably. `phase_type`, `clippy_cmd`, `concurrency`, `direct_runtime`, `isolate`, `parallel`, `member_check` and `diagnostics` are real submodules with named imports (no `use super::*` outside test modules) and their aliases are gone. Beyond the mechanical moves:
   - `resolve_serial_builds` returns a `SerialBuilds` decision whose `reason()` the planner narrates through `Narrator` and `brokkr clippy` through the console, so `concurrency` no longer depends on the planner.
   - `TestAllowPlacement` moved beside `LaneEnv` in `prepare`, and `TestAllowNotes` to its only caller, `test_phase`; the note formatter's `Err` arm was unreachable (placement errors propagate out of `lane_env`) and went with its test.
   - `probe_is_narrowed` moved to `clippy_cmd`, `phase_sweep_tag` to `reporter`, `binary_list`, `Listing` and `toolchain_libdir` to `direct_runtime`. The envelope reads `BuildRuntimeIndex` through accessors that keep every build-script run and every repeated bin path (so both refusals still fire), and its tests build the index from artifact records. `DirectRuntime::for_tests` replaced `prepare`'s struct literals.
   - Tests followed their owners: the diagnostics suites left `test_execution_tests.rs` for `diagnostics`; `parallel`'s forwarded-args, promotion and repro-line tests moved to `selection` (`forwarded_args_tests`); the snapshot test moved from `concurrency` to `prepare`. The cross-producer argv tests stay in `test_execution_tests.rs` and reach `clippy_args` and `doc_args` through `pub(super)` and a `cfg(test)` import.
   - The `BTreeMap` import `isolate` carried for the splice now sits in `prepare.rs`, and the `Mutex`, `Duration` and `Instant` imports `parallel` carried for `watchdog` sit in `watchdog.rs`.
3. **Fold `test_execution_tests.rs`** into a `#[cfg(test)] mod tests` under whatever `test_execution` becomes.
4. **The core cluster** (`phase_type`, `check_plan`, `phase`, `prepare`, `parallel`, `report`): convert, or redesign into a few real modules if it is one pipeline. The hard part; step 1 sizes it.

   **Result (done).** Design sparred to consensus with a codex reviewer before any code, the landed commits reviewed by a fresh one after. Six commits, each green under `brokkr check` (2820 tests throughout, none lost). Every step 1 fragment except `test_phase` and `nextest_lane` is a real module with named imports; the shape is step 1's redesigns, not a mechanical conversion:
   - **Run context.** `watchdog` owns `CheckRun`; its journal, report state and once-per-sweep notices change only through its operations (`open_journal`, `append_journal`, `close_journal`, `report`, `first_notice`), so `accounting/journal.rs` no longer reaches into `run.journal`. `in_phase` and the phase guard moved in from `phase.rs` and return the work's own error; `phase.rs` attributes it (`CheckFailure::at`). The clock and the watchdog stay one file: every operation on the clock word takes part in the one atomic ordering. `report` owns `ReportState` (the mutex and the once-only poison flag, released before the poison is reported). `continuation` is `accounting::continuation`; `reconcile_run` moved to `accounting::reconcile` as the replay entry; `close_run_journal` and the notice functions moved to `watchdog`.
   - **`test_execution` and `binaries`.** `binaries` is `artifacts`, the pure decoder (its `ArtifactStream` fields are the decoded facts). `cargo_call` holds `run_check_cargo` (still sampling the phase before the spawn), enumerating a selection's binaries, `cargo_build_status` (first terminator, reporting only) and the feature-unification refusal. `support` holds the `build_packages` pre-build and its fingerprint, `serial_lane` the serial lane with `BuildVerifier` (last terminator) and the `SerialPlan`/`GateCheck` types. `reporter` took `describe_sweep`. `selection` took `CargoTargetSelector`, `lane_kind` and the argv builders (`cargo_selection_args`, `support_selection_args`, `serial_target_args`, the doctest predicates), which also frees `accounting/plan.rs` from the splice; `ReproLine::parallel_binary` takes a kind and target rather than a decoded `TestBinary`, so selection does not depend on artifacts.
   - **Step 3, done here.** `test_execution_tests.rs` is gone. Its suites went to what they test: the serial suites to `serial_lane`, the pre-build and support artifact tests to `support`, `decide_active_sweeps` to `activation`, forwarded args, CLI package scope, serial target args and carrier derivation to `selection`, describe tests to `reporter`, the verdict line to `verdict`, the cargo lint argv to `diagnostics`, the doctest predicates to `accounting::plan`, the sweep env tests to `build_purpose::environment`, the libtest format test to `test_runner::invocation`. The cross-producer argv tests are the `cfg(test)` module `argv_contract_tests`. The prepare-owned tests that sat in `binaries` and `coverage` moved to `prepare` and `prepare::universe`.
   - **Planner and orchestration.** `check_plan` absorbed `phase.rs`'s planner helpers, their tests and the argument-preview policy (now `CHECK_PLAN_POLICIES`). Feature-drop narration for `brokkr test` is in `reporter`; the planner narrates the same lines through `Narrator`. `phase` is command orchestration. `run_sequential_resolutions` moved into `test_phase.rs`.
   - **`prepare`.** A real module and the sequencing owner, with children `lane_env` (target, environment, target refusals), `doc_facts` and `universe`.
   - **The `coverage`/`prepare` cycle.** `prepare::universe::enumerate_universes` walks the lanes, caches each shape resolution (failures included) in first-seen order, keeps the stop boundary between lanes and returns per lane `NotApplicable` (doc-only), `Unjudged` or `Judgeable`, with the incomplete notes. `coverage::judge_policy_universes` turns that into shape records and dead filters; shape completeness is computed as before. Coverage no longer calls back through `Preparer`.
   - **Prepared-lane handoff.** Taken from step 5, as the step 1 prerequisite for `coverage`: `assemble_nextest_lane` and `prepare_nextest` return a `NextestAssembly` (engine payload plus inventory evidence), and `PreparedLane::from_nextest` builds the record on both the prebuilt and the fallback path, each keeping its digest source.

   Boundary with step 5, as drawn: step 5 converts `test_phase` and `nextest_lane` (still spliced, with their aliases) and decides what else their conversion needs. Until then they read the converted modules through named imports in `check_cmd.rs`, including a block of crate imports kept there only for them.

   Left over:
   - `check_cmd.rs`'s head doc still states the splice rule step 1 found overstated; step 7 rewrites it.
   - Step 6's leftover is untouched: `check_cmd` still names `LintName`, `LintTool`, `is_cargo_lint`, `reaches_test_build` and `test_phase_allow_flags` through `config::check`. Pointing the `check_cmd` paths at `config::lints` is now unblocked; deleting the re-export is a `config` edit.
5. **The test-lane fragments** (`test_phase`, `nextest_lane`, `direct_runtime`, `binaries`, `member_check`, `coverage`). Once `coverage` is a module, rename `nextest_disposition` back if that reads better.

   **Result (done).** Sparred to consensus with a codex reviewer. `check_cmd.rs` has no `include!` and no rustfmt alias left, and its head doc now states what step 1 found (a child reads its ancestors' private items, so a compiling conversion proves nothing about ownership); step 7 is down to the `fmt_cmd` guard test and `config`, which step 6 already cleared.
   - `test_phase` is a module as it was, keeping `run_sequential_resolutions`. `LaneArgs`, `TestAllowNotes::new` and `run_test_lane` are `pub(super)` for the one `prepare_tests` case that drives a lane after a recorded preparation failure; it stays in `prepare` because it drives `prepare_profile` through a preparer, local to the test, that always fails.
   - `nextest_lane` is the engine adapter (build, assembly, the `run_nextest_sweep` hand-off, the policy catalogue and the `Cargo.lock` version read), with four children: `disposition` (the old `nextest.rs`, `nextest_disposition` renamed `classify`), `engine_config` (the one fixed profile, loaded through `fixed_profile` from the synthesized file it alone writes and drops, the cargo `[env]` file, and `is_generated_config_name`; discovered Cargo config files pass through unowned), `filter` (sweep filters as one engine conjunction; parses against the same package graph the profile came from) and `run` (`run_nextest_engine`, the event-to-journal reduction, `engine_result`, `cancel_cause`). The run child reads `NextestPrepared`'s private fields as a descendant, so the payload stays opaque to `prepare` and `test_phase`. Tests moved to the child they exercise; the real-engine tests stay in the parent.
   - Dropping the splice imports exposed tests that reached items through `check_cmd`'s glob (`argv_contract_tests`, `accounting::plan`, `isolate`, `coverage`, `direct_runtime`); they now import from the owners. `check_cmd.rs` lost every private re-export only the splices used.
   - Step 6's leftover is done: `check_cmd` names the lint items through `config::lints`, and `config::check`'s re-export is gone.
   - `brokkr.toml`'s `preserve-io-error-causes` and `catalogued-time-budgets-have-one-owner` textlints still listed `binaries.rs` and `test_execution.rs`, deleted by step 4, so those files' successors went unlinted; they now list `artifacts.rs`, `cargo_call.rs`, `serial_lane.rs` and `support.rs`. A textlint `paths` entry naming no file passes silently.
6. **`config`'s five fragments** (`schema`, `parser`, `compose`, `user`, `tests` under `src/config_parts/`): same audit and conversion.

   Done; `config` has no `include!` left. The audit:

   | Fragment | Verdict | Became |
   |---|---|---|
   | `compose.rs` | convert: owns include traversal, merge rules and provenance behind `compose`, `compose_user_only` and `ConfigSources` | `config::compose`, which now returns `ConfigSources` owning the composed table (it used to be set later by `load_with_sources` and empty otherwise) |
   | `user.rs` | convert, as composition's child: it only feeds the merge | `config::compose::user` |
   | `schema.rs`, `parser.rs` | redesign: split by layer (every type, then every decoder), so no file owned an invariant | one module per section family, each holding its types, decoder, validators and tests: `check` (the `[[check]]`, `[test]`, `[[quarantine]]` and `[[lint_sweep]]` aggregate, `Claim`, `Cadence`, phase universes, the filter-floor policy), `lints` (the lint half of the old `check.rs`), `hosts`, `keys` (the top-level key grammar: `SECTIONS`, `VALUE_KEYS`, `is_host_key`), `textlint`, `script_check`, `gremlins`, `header`, `manifest`, `rustdoc`, `deps`, `dependency_rules`, `member_check`, `fixture_lint`, `programs`, `invocation` (`cargo_env`, `capture_env`, `strip_rustflags`, `disable_toolchain`) |
   | `tests.rs` | convert and distribute | domain tests moved to their modules; `tests.rs` keeps whole-config, cross-layer and grammar tests as a real `#[cfg(test)]` module; `test_support.rs` holds the shared fixtures |

   `config.rs` keeps `DevConfig`, the assembly order (which is also the order several invalid sections report in) and named re-exports, so `crate::config::X` paths still resolve.

   Left over:
   - `config::check` re-exports `LintName`, `LintTool`, `is_cargo_lint`, `reaches_test_build` and `test_phase_allow_flags` from `config::lints` because `check_cmd` names them through `config::check` and was off limits during this step. Point those `check_cmd` paths at `config::lints` and delete the re-export.
   - Considered and deferred: make `DevConfig` hold one validated sweep aggregate in place of four separate fields (`check`, `test`, `lint_sweeps`, `quarantine`). No production caller bypasses load validation today, and the change would reshape what every `check_cmd` reader reads.
7. **Retire the alias mechanism.** With no module-splitting splices left in `check_cmd` or `config`, delete the alias blocks, simplify or retire the `fmt_cmd` guard test so a module-splitting `include!` cannot come back, and update `reference/check-internals.md` and module docs.

   **Result (done).** Sparred with a codex reviewer. The step was framed wrong: no module-splitting alias was left to delete. The six remaining aliases are five in `src/lock/mod.rs` for the bin-shared lock splices, which step 10 retires, and `build.rs`'s alias for the launch helper, which is no include and outlives the lock crate. Deleting the lock aliases now, or turning those includes into `#[path]` modules, would be throwaway work: record plus codec and probe plus tokens share one namespace, and step 8 already drew a different final boundary for them. So step 7 closes `include!` and freezes the lock splices. `fmt_cmd`'s test (`include_is_closed_to_the_shared_lock_sites`) now checks:
   - `SITES` lists the ten allowed include sites, each as including file, inline module path and target. The item-position sites found in `src/` and `build.rs` must match it exactly, one entry per site, so a duplicate or a new splice of a lock file elsewhere fails too.
   - A token scan counts every spelled `include!` per file (in fn bodies, expressions, macro arguments, computed paths). A count that differs from that file's item sites fails. String-literal fixtures do not count. It checks source spelling, not macro expansion.
   - The `cfg(false)` aliases must equal `ALIASES` plus the helper alias, and `user_dirs/paths.rs` and `lock_layout.rs` must still be ordinary modules of `src/user_dirs.rs`. Each included file needs exactly one way into rustfmt's walk. The old check pooled declarations from every file, so an alias in an unreached file could satisfy it.

   Step 10 deletes its `SITES`, `ALIASES` and `MODULES` entries. When they are empty, the test reduces to "no `include!`" plus the helper alias. `reference/check-internals.md` never described the mechanism, so it needed no change. `check_cmd.rs`'s head doc was already rewritten in step 5.
8. **Bin-shared source self-containment.** For each cluster the guard, results server or `build.rs` recompiles by `#[path]` or `include!`, confirm it does not lean on `crate::` paths that resolve only in one unit, and fix the boundaries for the internal crates (lock; bench store; paths and policies). Record them here.

   **Result (done, no code change).** Sparred with a codex reviewer. No shared file reaches a `crate::` or `super::` path that fails in a unit that mounts it; the contracts are implicit and are these:
   - `lock_record.rs` reads `super::lock_probe::protocol::AUTH_KEY` (needs a sibling `lock_probe`); `user_dirs/lock_layout.rs` reads `super::paths::protocol` (needs a sibling `paths`). So `lock_protocol.rs` is compiled twice in both main and guard, once under each. `lock_tokens.rs` is spliced into `lock_probe` to reach the private `Hex128`.
   - `lock_record_codec.rs` (main only) uses `crate::process`, `crate::startup::var` and `super::AcqId`.
   - The launch helper is its own rustc unit built by `build.rs`; its `crate::protocol` resolves at its root. `launch/protocol.rs` and its nested `sha256.rs` are compiled by main, `build.rs` and the helper.

   Shares the list above missed (the build stamp, provenance and regular-file shares are crates since step 14): `fstrim_wire.rs` is mounted by `src/fstrim.rs` and the helper.

   Boundaries for the internal crates:
   - **Lock crate** (step 10): protocol constants (with the `auth` key moved into them), nonce, hash and identity tokens with `Hex128` kept private, the flock probe, the lock layout and the pure HOME and state-root rules, with env reading left to callers. One protocol module, not two. The general record splitter and the full codec stay in brokkr with the holder: the codec samples live process identity (boot id, namespaces, `/proc`), and an identity trait would have to cover those operations too. If a second consumer needs the format, split pure encode and decode over recorded values from live sampling. The guard's own bounded auth reader stays as is (first occurrence; distinct missing, empty, malformed and oversized outcomes). Check external users of `PrivateDir` and `RunToken` (litehtml, DB UUIDs) when choosing its public surface; non-lock `user_dirs` policy stays in brokkr.
   - Rejected: one catch-all shared crate, which would merge the guard's, server's and freestanding helper's dependency needs.
9. **Workspace of one.** A root `[workspace]` with the existing package as its only member; adjust `brokkr.toml` and the check pipeline if needed; fix AGENTS.md's "No workspace". Nothing moves.

   **Result (done).** Sparred to consensus with a codex reviewer over four shapes: bare `[workspace]`; that plus hoisted lints and package metadata; that plus every dependency hoisted; a virtual root with the package moved (rejected: nothing moves, and `CARGO_MANIFEST_DIR` uses, `build.rs`'s companion-target read and the `include_str!` of `Cargo.lock` assume the package root is the repo root). Landed the second:
   - `Cargo.toml` has `[workspace]` (`resolver = "3"`, which edition 2024 already implied; no `members`, the root package is implicit), `[workspace.package]` with edition and license, and `[workspace.lints.clippy]`; the package inherits all three. Dependencies stay on the package: one consumer, and a shared declaration would merge features (tokio's dev-only `test-util` would reach normal builds). Step 10 hoists what the lock crate shares (`libc`), with per-use features left at the use sites.
   - `build.rs` lints the launch helper by reading the manifest's Clippy table itself, and read only `[lints.clippy]`; after the move it would have linted the helper with no policy and passed. `helper_lint::manifest_lint_flags` now resolves `[lints] workspace = true` through the same manifest's `[workspace.lints.clippy]` and refuses an inheriting manifest without `[workspace.lints]`; a test checks both forms render the same flags.
   - `brokkr.toml` enables `[manifest] lints_workspace_required`. The rule applies only to manifests with an authored `[lib]` or `[[bin]]`, so step 10's lock crate must declare `[lib]` explicitly or a missing `[lints] workspace = true` passes.
   - The root `[workspace]` changes what lies above anything generated inside the checkout. `worktree_lock::tests` asserted a scratch-dir standalone package is its own lock root, true only while the root was no workspace; the rule is now `own_root`, tested apart from the host's ancestors. `scripts/smoke-nextest-lane.py` (not run by `brokkr check`) generated a package under `scratch/` without its own `[workspace]`, which cargo now refuses; it declares one, and the smoke passes. Other generated fixtures already declared their own.
   - Metadata, package selection (`default_package`), the nextest lane, the test-code classifier, deps and worktree code see the same members and targets; check stayed at 2821 tests.

   For step 10: the root stays Cargo's only default member, so make `brokkr check`'s selection reach the lock crate and confirm its moved tests run; keep `brokkr test`'s single-package default if it should still target the CLI.
10. **Extract the lock crate** (`publish = false`): move the lock cluster, make the guard and main bin depend on it, delete their `#[path]` and `include!` copies. Keep the guard's dependency tree small.

   **Result (done).** Sparred to consensus with a codex reviewer over four shapes: one crate with step 8's boundary (landed); parse-only tokens in the crate with minting left in brokkr (rejected: needs `Hex128` constructors public); two crates, protocol-only for the guard plus a full one (rejected: a library's unused pub items cost the guard nothing, and it already links xxhash); the codec moved too (rejected in step 8). `brokkr check` green, 2819 tests: the 2821 before minus the HOME and queue-name tests, which used to run in both bin harnesses and now run once in the crate.
   - `brokkr-lock` at `crates/lock/`: explicit `[lib]`, inherited edition, license and lints, deps `libc` and `xxhash-rust` only, both hoisted to `[workspace.dependencies]` with features at the use sites. Modules `protocol` (with `AUTH_KEY`, compiled once per unit now, not twice), `token` (`Hex128` private, `from_bytes` takes `&[u8; 16]`; `identity_bytes` is a free function, the peer of the tokens, since `db/types.rs` uses it for UUIDs), `probe` (`try_shared` takes a `BorrowedFd` and documents the open-file-description semantics), `layout` (`PrivateDir`, `LockLayout`, documented that the directory passed must come from that layout) and `home` (`checked_home` over a caller lookup, `state_dir_at`).
   - `lock_record.rs` is gone: the guard's bounded reader and `decision_probe` compare against `protocol::AUTH_KEY`, and `fields` and `AUTH` folded into the codec, now the real module `src/lock/schema.rs` (`crate::lockfile::schema` as before). The guard mounts no lock file by path; its remaining `#[path]` mounts are the non-lock ones step 8 listed.
   - Callers name `brokkr_lock::RunToken`, `AcqId`, `Nonce`, `AuthHash`, `PrivateDir`, `LockLayout` and the `GUARD_*` constants directly; `crate::lockfile` and `crate::user_dirs` no longer re-export them (`user_dirs` keeps `brokkr_state_dir_at` as an alias of `home::state_dir_at`).
   - Selection: `members = ["crates/lock"]`, `default-members = [".", "crates/lock"]`, so check's bare selection builds, lints, documents and tests the crate. `brokkr test` keeps `default_package = "brokkr"`; reach the crate's tests with `brokkr test -p brokkr-lock NAME`. `scripts/guard-decision-probe.py` builds with `-p brokkr` so its selection stays one package.
   - `fmt_cmd`'s test is `no_source_file_includes_another`: no `include!` spelled in `src/`, `crates/` or `build.rs`, and the launch helper's alias is the only `cfg(false)` one.
   - Source gates: the general textlints (`comments-never-cite-notes`, `brokkr-state-paths-use-layouts`, `cargo-home-has-one-resolver`, `procfs-clock-tick-source`) cover `crates/**/*.rs`; the state-path rule's dead excludes now name `crates/lock/src/protocol.rs`. `check-docs-source-paths.py` refuses an existing `crates/...` path and reads member sources for type names.

   Left over:
   - Binding `LockLayout` to its validated directory as one opened handle would make a mismatched directory unrepresentable. No caller mismatches them today; it is API hardening for its own step.
   - The other `src/**/*.rs` textlints (output, startup, child-env catalogue) name main-binary owners and were left off `crates/`; a new member that should obey one needs adding.

11. **Extract the policy crate** (`publish = false`).

   **Result (done).** Sparred with a codex reviewer over two shapes: the macro exported with main, the guard and the server each re-exporting it at `crate::policy` so call sites keep `crate::policy::declare!` (rejected: the aliases exist only to keep the old spelling, and every unit root would still have to provide a `policy` module); and call sites naming the crate (landed).
   - `brokkr-policy` at `crates/policy/`: `Policy` (public fields), `Value` (with its serde shape for the script policy JSON) and `#[macro_export] declare!`, expanding through `$crate::{Policy, Value, declare}`. Dependency `serde` only, hoisted to `[workspace.dependencies]`. A crate test covers one expansion.
   - All 80 call sites spell `brokkr_policy::declare! { pub(crate) NAME in "owner" { ... } }`. The catalogue's visibility is required, matched as literal `pub(crate)` or `pub` arms, since a `vis` fragment accepts an empty visibility and would turn an omission into a private catalogue. The bench store moving to its own crate makes its catalogues `pub` and re-exports them publicly for the CLI index.
   - `src/policy/declaration.rs` is gone, with the guard's and server's `#[path]` mounts of it; `src/policy.rs` is only the index and imports the types from the crate. The `bench-store-self-contained` textlint lost its `crate::policy::declare!` exception.

12. **Extract the SQLite lifecycle and the flag codec** (`publish = false`), so the store crate has sibling dependencies rather than `#[path]` children that non-store code reached through `bench::store`.

   **Result (done).** Sparred with a codex reviewer over three shapes: two crates (landed); one crate holding both (rejected: unrelated contracts, and a future codec consumer would inherit a SQLite dependency); main-crate modules the store and server mount by path (rejected: more `#[path]` mounts, and main would load each file twice).
   - `brokkr-sqlite` at `crates/sqlite/` (deps `brokkr-policy`, `rusqlite` with `bundled`; `rusqlite` hoisted to `[workspace.dependencies]`, `backup` stays on the root package, which calls the backup API). Items are `pub`, so the `dead_code` allowances on `Writable::memory` and `from_backup` are gone; `SQLITE_POLICIES` is `pub`, owner `crates/sqlite/src/lib.rs`, indexed as `brokkr_sqlite::SQLITE_POLICIES`.
   - `brokkr-cargo-flags` at `crates/cargo-flags/`, std only.
   - Callers name the crates: the store's `schema.rs` and `document.rs`, `db/store.rs`'s facade, `rustflags.rs`, `config_parts/bench.rs`, `bench/params.rs`.
   - `build.rs` watches `crates` for the dirty stamp; before this, an unstaged edit under `crates/` (lock and policy too) relinked the binaries with a stale stamp.
   - `diagnostic-paths-use-output` covers `crates/**/*.rs`, its fixture at a crate path; the sqlite `display-contract` marker stays.
   - The `bench-store-self-contained` rule's comment and `reference/bench-store.md` now list the store's direct dependencies separately from what the regex checks (no `crate::`, no HTTP namespaces). Once the store is its own crate, `crate::` names the store itself and the boundary needs a different check.

13. **Extract the bench store** (`publish = false`): persistence, schema, documents and the wire contract, depending on the policy, sqlite and cargo-flags crates.

   **Result (done).** Sparred with a codex reviewer over four shapes: the crate plus a `crate::bench::store` alias so consumers keep their paths (rejected: a module path that owns nothing); the crate named directly by every consumer (landed); the crate also absorbing `store_tests.rs` (deferred then, since the tests reached brokkr's scratch allocator, sidecar and evidence adapter; done later, once the allocator became a shared crate: the store's own tests and the marks tests moved into the crate and only the adapter's tests stayed in brokkr, as `src/bench/evidence_tests.rs`); wire split from persistence (rejected: `wire::serve` dispatches into `Store`).
   - `brokkr-bench-store` at `crates/bench-store/` (deps `brokkr-policy`, `brokkr-sqlite`, `brokkr-cargo-flags`, `rusqlite`, `serde` with `derive`, `serde_json` with `float_roundtrip` on its own edge, `toml`, `xxhash-rust` with `xxh3`; `serde_json` and `toml` hoisted). Every earlier dependency list omitted `toml`, which `Placement::carries` uses to read a `--config` rustflags list; the textlint never checked dependencies, so nothing caught it.
   - The server drops its `#[path]` mount and every `dead_code` and `unused_imports` allowance that existed because one unit used a part.
   - Catalogues are `pub`, indexed as `brokkr_bench_store::...`, owners under `crates/bench-store/src/`. Items main uses are `pub`; `schedule` is private behind its re-exports.
   - `search.rs` and `db/like.rs`'s pattern builders merged into `brokkr_sqlite::search`, with `LIKE_ESCAPE` beside the escaping it pairs with; `db/like.rs` keeps `require_prefix`, which returns `DevError`.
   - Test-only surface gone: `Store::load` (tests read `run(uuid, true)`'s document), `Store::conn` (tests open a second connection through `brokkr_sqlite::Writable::existing`), `StoreError::outcome_uncertain` (the envelope test states each kind's expectation). `wire_tests.rs` and the legacy schedule decoder's test moved into the crate; `SHIPPED_PROTOCOLS` stays `cfg(test)` there.
   - The `bench-store-self-contained` textlint is retired for the `bench-store-is-a-leaf` dependency rule, an allow-list of every dependency kind.
   - Follow-up (done): main no longer mounts the server's `endpoint.rs`. It is `brokkr-results-client` at `crates/results-client/` (deps `brokkr-bench-store` and `ureq`, hoisted), named by `config_parts/user.rs`, `bench/remote.rs` and deploy; its items are `pub`, so the three one-unit `dead_code` allowances went. Sparred over four shapes: the crate (landed); the file under `src/` mounted by the server (rejected: keeps a `#[path]` mount); the store behind a feature (rejected: the store takes no HTTP client); all of `remote.rs` moved (rejected: it owns brokkr's console and policy catalogue, and its agents differ from deploy's on purpose). No dependency rule for the new crate: a two-name allow-list checks a manifest inventory, not the wire-only boundary. `ResultsServer.endpoint` stays `ureq::http::Uri`; a base-only newtype would guard a constructor nobody has.

14. **The results server's remaining mounts** into small leaf crates, no catch-all.

   **Result (done).** Sparred with a codex reviewer over four shapes: five leaf crates (landed); the build stamp and regular-file opens merged into one std and libc crate (rejected: different open contracts, deploy pins before opening while the stamp reader opens nonblocking and checks after, and unifying them would change behaviour); the server as its own package exporting its catalogues (rejected: main would link server code, and `build.rs`'s companion discovery requires the server's `[[bin]]` in the root manifest); the server's catalogues inside `brokkr-policy` (rejected: domain values in the macro crate the guard and store also take).
   - `brokkr-paths` (std only): the operator path renderer. `src/output.rs` re-exports it as `output::paths`, so the CLI's one process-wide anchor and per-thread absolute mode also govern what the build stamp renders. The guard also takes it, so its `output/paths.rs` mount went too.
   - `brokkr-provenance` (std only): Git object IDs and cleanliness, named directly by `git.rs`, `version_cmd.rs` and bench results, and a build-dependency of `build.rs`, whose mount of it went.
   - `brokkr-build-stamp` (libc, paths, provenance): the ELF stamp reader, formerly `src/elf_section.rs`; its tests run once, in the crate.
   - `brokkr-fs-regular` (libc): the pinned regular-file opens `fs_probe` re-exports; their tests now live in the crate, on `brokkr-test-scratch`.
   - `brokkr-server-policy` (policy): the limits and deploy catalogues, `pub`, indexed by `src/policy.rs`; owner strings still name the server files that enforce them.
   - The dead-code allowances the mounts needed are gone. The `preserve-io-error-causes` and `catalogued-time-budgets-have-one-owner` textlints list the new files. The four console rules (`operator-prefixes-use-output`, `padded-operator-prefixes-use-output`, `standard-streams-use-output`, `warnings-use-output-levels`) now cover `crates/**/*.rs`, since no internal crate has a console; the other `src/**/*.rs` rules name main-binary owners (Cargo config names, child env, startup snapshot, the rustc probe, the dellingr seam) that no moved file touches.

15. **The guard's remaining mounts** into small leaf crates, no catch-all.

   **Result (done).** Sparred with a codex reviewer over five shapes: three leaf crates plus the auth line codec in the lock crate (landed); one guard-support crate (rejected: catch-all); `exec_fd` inside the lock crate (rejected: the launcher, fstrim and the fixture lint use it for descriptors that are not the lock's); the guard as its own workspace package so its dependency set is a real, rule-checkable manifest (rejected for now: `cargo install --path .` would stop installing it, `build.rs`'s companion discovery and the install predictor assume one bin-carrying package, and the guard's runtime weight is what it links, which its source already bounds; Cargo still builds the root package's whole dependency graph for a guard-only build); the guard's catalogue in its own crate or duplicated as a const (rejected: the catalogue had no owner besides the reader).
   - `brokkr-child-env` (std only), `brokkr-exec-fd` (libc), `brokkr-rustc-args` (std only, which the guard's tests alone take). Every caller names the crate; the guard and its decision probe alias `brokkr_child_env as child_env` file-locally. The `dead_code` allowances the mounts needed are gone.
   - The `auth` line on the lock inode moved into `brokkr_lock::auth`: the holder's writer and the guard's bounded reader (first occurrence, distinct I/O, cut-short, encoding, missing and malformed outcomes) in one module, with the read budget's catalogue `AUTH_POLICIES` (owner `crates/lock/src/auth.rs`). Its old comment justified 8 MiB by a thread ID written before `auth`; the inode holds one short line, so the value now reads as a reader budget. `brokkr-lock` takes `brokkr-policy`, which the guard already linked.
   - The guard's crate root is `src/bin/rustc_guard/main.rs`, so `decision_probe` is an ordinary module.
   - `child-environment-keys-use-catalogue` covers `crates/**/*.rs` now that its catalogue lives there.
   - Cross-unit `#[path]` mounts remain only in `build.rs` and the fstrim wire file. Intra-crate `#[path]` declarations (config parts, lock service, test modules, the launch protocol's `sha256.rs`) are module layout, not shared source.

### Candidate shape (undecided)

Publish only what siblings depend on, as two small crates that version independently:

- **The FIFO codec** (`brokkr-marker-fifo`, not yet published): the runtime dependency for producers. Its wire format is versioned separately from crate semver and changes rarely.
- **Test scratch** (`brokkr-test-scratch`, point 2 of the proposal, not yet published): a dev-dependency siblings take by path or git. It stays a crate separate from the codec, so its churn never reaches the codec's releases and no feature-unification question arises.

The lock is not published. Its record and protocol stay internal, free to change without semver obligations, until a sibling actually needs to take or inspect the machine lock.

Everything else stays unpublished: the `brokkr` package (binary and helper bins) and internal machinery such as the lock cluster. The internal clusters are `publish = false` workspace crates sized as the code wants, rather than modules forced into a few published packages.

Stance for now: the binary is not published. Publishing it may be wanted later (`cargo install brokkr` on a fresh host without a clone). Keeping that door open costs little, since folding or publishing crates later is easier than unpicking published ones. What publishing it would take:

- A published crate can depend only on published crates (`cargo publish` refuses version-less path dependencies), so every internal crate the binary uses must either be published (under names nobody else is meant to depend on) or folded into the binary's package as modules.
- `build.rs` stamps git provenance, and a crates.io tarball has no `.git`; it needs a fallback, and whatever keys on the commit must accept it.
- A release cadence for a tool that otherwise tracks master.
- Host setup `cargo install` does not do stays manual: the root-owned `brokkr-fstrim` helper and the rustc guard.

Exceptions to "no shared source by path": `brokkr-fstrim` keeps its single `#[path]` wire file (or a tiny crate of its own) so the root-owned helper stays small enough to audit, and `build.rs` keeps `#[path]` for its shared files.

### Packaging facts

- The crates.io name is `[package] name`; the executable name is `[[bin]] name`. `cargo install <package>` installs the bin under its own name (ripgrep installs `rg`). Each bin target keeps its name through its own `[[bin]]` table.
- Siblings can start on `path` or `git` dependencies; publish once the formats settle. A git dependency on a moving brokkr master is fragile.
- The FIFO wire format has its own version (`WIRE_VERSION`), separate from crate semver, since brokkr reads old producers indefinitely. The codec has no dependencies and no cfg; it is small enough that a no-op build when measurement is off buys nothing.

### Sibling-facing shape

The allocator is sibling-usable (point 2). Not built on top of it:

- Generic helpers a sibling might share: pbfhogg's guard (`TestScratch` with `child`, `cell`, `deny_write`, `keep`), `Bell` and the `refused` / `unwound` assertions; broadarrow's per-call naming, `command_in_scratch`, `socket_route`, `workspace_test_binary`, loopback HTTP mock and doc-contract parsers. `HangBound` relies on libtest thread names and may read `<unnamed test thread>` under nextest or a custom runner.
- A brokkr-exported scratch root cleared at run start stays refused (point 2). A sibling that adopts the allocator needs no run-boundary clear; pbfhogg's `script_check` clear of `data/test-scratch` must never be pointed at `.brokkr/test-scratch`, whose live run directories only the allocator's lease can judge.
- Domain fixtures stay in each project.

### Comparison

| | pbfhogg `test-scratch` | broadarrow `test-scratch` + `test-support` | piners `test-support` |
|---|---|---|---|
| Form | real leaf crate | two crates, coupled to broadarrow internals | not a crate; `#[path]`-included source files |
| Location | `<repo>/data/test-scratch`, no override by design | `<repo>/.scratch`, `BA_SCRATCH_DIR` override | `<repo>/scratch` |
| Naming | random (`tempfile`) | deterministic, 16 `flock` slots per namespace | random (`tempfile`) prefix |
| Cleanup | drop deletes, unwinding keeps; brokkr `script_check` empties before tests and verifies empty after | kept for inspection; abandoned slots age-swept after 24 h | drop deletes the child; a killed test leaks |
| Privacy / durability | none | 0700; refuses tmpfs, ramfs, overlayfs | none |
| Repo root | `CARGO_MANIFEST_DIR/../..`, asserts `[workspace]` | walk up to a `[workspace]` `Cargo.toml` | `CARGO_MANIFEST_DIR` two levels up |

brokkr's own tests use a fourth scheme, `brokkr-test-scratch`'s leased `.brokkr/test-scratch/run-<token>/` under a declared root (point 2), which the siblings can adopt.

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
- `workspace_test_binary(name)`: resolves a binary in `BROKKR_TEST_BIN_DIR` (read via `harness_env`). Panics if the name is not one component, the variable is missing, empty or relative, or the file is absent or not regular. Never guesses from `current_exe` or the target dir; proves existence, not freshness. The only code coupling to brokkr. brokkr names it in `brokkr-child-env` and sets it in `build_purpose/environment.rs` to `<target>/debug` or `<target>/release`; broadarrow's `workspace-test-binary-directory-spelled-once` textlint allows the name only in test-support.
- Private slot scheme: `scratch_base()` wraps test-scratch's and adds a once-per-process durability proof; namespace key `CARGO_PKG_NAME/<exe stem without the -<hex> hash>`, hashed to 12 hex; lowest free of 16 advisory slots for the whole process; `build_scratch_root` creates the flat root, claims, registers and recreates it. A 17th concurrent process of one binary panics. The 48-byte `TEST_SOCKET_LEAF_BUDGET` assumes the fixed 12-hex width.

### Generic modules

- `loopback_http`: `LoopbackHttpExchange::raw`, `::get_json(path, status, body)`, `.delay_response_by`, `.capture_request`; `LoopbackHttpMock::start(exchanges, read_timeout, request_cap)` returns address, captured-request receiver and server handle. Binds `127.0.0.1:0`, one connection per scripted exchange in order, non-blocking accept with a 10 s deadline and 5 ms poll, reads headers and content-length body, asserts GET, HTTP/1.1 and path (an expected path with `?` may match a `&...` suffix), sleeps the delay, writes the raw response. Plain std threads, no tokio. Failures panic on the server thread and surface only on join; malformed content-length panics; POST must use `raw` without a path check.
- `doc_contract`: `marked_region` (exactly one region between exact markers), `marked_regions` (all; panics on unmatched, reversed, nested, empty or equal markers), `backticked_two_column_rows` (parses `` | `name` | `value` | `` rows into a map; panics on malformed rows and duplicates). std only.

### Domain fixtures (not reusable)

Fed-session and piners fixtures: `fixture_session_data_root`, `committed_policy_json_fixture`, `declare_fixture_instrument`, `fixture_source*`, mincontract injectors (two near-duplicate implementations), `ba_timeframe`, `bucket_grid`, `lane_grid_pair`, `base_feed`, a five-wrapper `fed_session_from_source*` ladder each with `too_many_arguments`, `fed_config_from_*`, `open_fixture_fed_session`, `seat_config_on_venue_feed`, `fixture_deployment_date` (fixed 2026-01-01), `examples_dir` and `docs_dir`. `limits` holds fixture constants and a generated frontmatter block. Re-exports from daemon-protocol and run-prep. Some doc comments are misattached.

### Dependencies and usage

- Depends on anyhow, piners-jiff, piners-calendar, piners-units, serde_json, piners-exec, piners-pipeline, piners-market, broadarrow-core, daemon-protocol and run-prep (each with `test-support`), and test-scratch; dev-dependency on file-lock. The only crate enabling run-prep's `test-support` feature. Linux only.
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

- The surveyed projects, and shepr and ratatoskr since, independently decided test data must stay inside the project, and each picked a different directory, naming scheme and cleanup owner. elivagar's `way_block_for_members` test helper still uses the system temp directory.
- The surveyed schemes anchor on compile-time `CARGO_MANIFEST_DIR`; none follows a moved checkout. ratatoskr's anchors on `current_exe()` at runtime.
- Two of three rely on brokkr behaviour (pbfhogg's run-boundary script checks; broadarrow's `BROKKR_TEST_BIN_DIR`), and piners guards against a brokkr-shaped failure (stray `.brokkr` dirs under crate cwds). brokkr is already part of the contract without owning it.
- Generic pieces nobody shares yet: pbfhogg's `HangBound`, `Bell`, refusal assertions and `deny_write`; broadarrow's `command_in_scratch`, `socket_route`, HTTP mock and doc-contract parsers; piners' temp-dir ban.
- None of the surveyed crates touch sidecar markers or FIFOs, except pbfhogg's harness wrapping `scratch()` as `marker_fifo()`.
