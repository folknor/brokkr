# Hygiene: Cargo, build, launch, install, worktrees, cleanup, deps and crit

Findings from the hygiene hunt: values with more than one owner, and assumptions about the host. Sibling files: `hygiene-host.md`, `hygiene-process.md`, `hygiene-stores.md`. Defects are in `bugs.md`. Nothing here has been verified.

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

Several hunters proposed the same rewrite: a typed Cargo invocation that resolves executable, physical cwd, environment, arguments, toolchain and output directories once, and is carried through preflight, execution, provenance and diagnostics. Most entries below are symptoms of that value not existing.

## CARGO-001 - Three compiler queries describe different compilers

Sites: `src/cargo/rustc.rs`, `src/target_platform.rs`, `src/rustflags.rs`, `src/check_cmd/test_execution.rs`, `src/test_runner/run.rs`, `src/check_cmd/selection.rs`, `src/deps/mod.rs`, `src/crit_cmd/stamp.rs`.
The cached plain `rustc -vV` runs `rustc` from the project dir. Target templates, target cfg and libdir use the selected `RUSTC` / `build.rustc` but skip wrappers and Cargo `[env]`. Launch preflight uses `CargoProbe` with both wrapper levels. So `{host_arch}`, runner and rustflags table matching, the direct loader path, the deps host graph and crit's stamp can each see a different host. `CargoLaunchConfig` gets its triple from the root-only probe, and the serial shim's fallback check and its installation use the ambient-cwd helper. `Platform::Host` mixes the brokkr binary's OS and arch with the probed triple's vendor and env. There are three `-vV` constructions in the probe owner. `RustcInfo` accepts empty or repeated fields, `TargetCfg` accepts any nonempty line as a fact, and failures flatten to `Build` text. Cross-target readiness checks a fixed `$sysroot/lib/rustlib/<triple>/lib`, and the Cargo version parser accepts only major `1`.
Enforcement: pass the selected compiler command and environment as a value, with a separately named ambient query where that's really the question. A wrapper fixture that changes the answer, and strict protocol decoders.
Reported by: check-orchestration, test-runner, cargo-integration, launch-and-install, worktree-clean-git-deps.

## CARGO-003 - Cargo config is read through several views

Sites: `src/rustflags.rs`, `src/cargo_config_strip/transaction.rs`, `src/cargo_config_strip/mod.rs`, `src/cargo_env.rs`, `src/guard.rs`, `src/crit_cmd/mod.rs`, `src/launch/runner.rs`, `src/git/tree_state.rs`.
Launch reconstruction walks ancestors, home and includes. Guard enrolment edits one home file. `[cargo_env]` parses `--config` arguments itself. The two config basenames are spelled in discovery, strip recovery, guard and crit. Launch preflight reads the files, calls `CargoLaunchConfig::discover` to read them again, and may read a third time for rustflags, so a concurrent edit gives one decision from several versions. The reader models Cargo 1.97 include normalisation and 1.98 `[env] relative` provenance, and its own comments note divergence on 1.94-1.96. The legacy probe opens `config` before checking it's a regular file (a FIFO blocks), modern selection uses `.exists()`, and includes have no byte, count or depth bound.
Enforcement: one immutable config snapshot per invocation, a bounded discovery interface with typed inspection failures, and supported-version fixtures.
Reported by: cargo-integration, launch-and-install, lock, config-cli-startup, convention-gates.

## CARGO-005 - Rustc argument grammar is implemented three times

Sites: `src/rustflags.rs`, `src/cargo_config_strip/matching.rs`, `src/bin/rustc_guard.rs`.
Cfg extraction keeps an operand-taking list. Strip groups `-C` and `-Z` and keeps operand-less lists. The guard has a conservative probe classifier. Strip matching is confined to one physical value, re-tokenises edited strings with `split_whitespace()` and joins with single spaces, so an operand relationship formed by merging layers is invisible. Its "removed" message records a physical edit even when an env source shadows it.
Enforcement: a shared argument grammar where the boundary permits, an argv corpus test, and a text rule against new standalone option tables.
Reported by: convention-gates, cargo-integration, lock.

## CARGO-012 - Target and build-dir isolation pins only one directory on many paths

Sites: `src/build.rs`, `src/runnables.rs`, `src/build_purpose.rs`, `src/build_purpose/environment.rs`, `src/check_cmd/fixture_lint/mod.rs`, `src/check_cmd/concurrency.rs`, `src/crit_cmd/mod.rs`.
Every builder that pinned only the target directory now pins the build directory to the same path where Cargo can represent it. Explicit sweep and fixture overrides, forwarded Cargo overrides and unrepresentable paths keep their precedence; check still serialises conservatively on a configured build dir; the disk gate still probes its pre-recipe paths.
Enforcement: one artifact and intermediate directory plan consumed by the gate.
Reported by: convention-gates, cargo-integration, launch-and-install, worktree-clean-git-deps.

## CARGO-014 - Plan, build, listing and execution observe configuration separately

Sites: `src/check_cmd/prepare.rs`, `src/check_cmd/test_phase.rs`, `src/check_cmd/diagnostics.rs`, `src/check_cmd/selection.rs`, `src/test_cmd/plan.rs`, `src/test_cmd/run.rs`.
Lanes without a build reuse their environment observation, the test phase reports actual lint placement, and focused `test` now runs selection under the prepare clock and checks `--timeout` on doc-only lanes before support builds. Eager validation stays partial, since scripts and Cargo children can write inputs later steps need, and direct launch is still validated after prebuild.
Enforcement: none beyond the documented ordering.
Reported by: check-orchestration, test-runner.

## CARGO-016 - Reserved target-directory names are weaker than ownership

Sites: `src/target_namespace.rs`, `src/clean/layout.rs`, `src/clean.rs`, `src/check_cmd/fixture_lint/mod.rs`, `src/test_scratch.rs`.
The reservation applies to profiles selected through brokkr. Cargo or another user of a shared target root can create `fixture-*`, `unify-*` or `rustflags-*` dirs that cleanup will claim. Comparison is case-sensitive, so two fixture names that differ only in case alias on a case-insensitive store. The bare prefix is rejected as a profile but skipped by cleanup. `read_dir` errors are lost and size walks undercount silently. Removed fixture entries leave output until an explicit clean. `target/test-tmp` is spelled by both the scratch allocator and the fixture classifier. The guard probe script writes a checkout-keyed dir under the target root under a name absent from the namespace.
Enforcement: allocate isolated outputs in a brokkr-owned cache root and clean only through it, or through positive ownership records.
Reported by: convention-gates, cargo-integration, test-runner, worktree-clean-git-deps, launch-and-install, lock.

## CARGO-017 - Cargo config stripping has gaps at its boundary

Sites: `src/cargo_config_strip/transaction.rs`, `src/cargo_config_strip/mod.rs`, `src/rustflags.rs`, `src/git/tree_state.rs`.
The transaction gaps are closed and documented. The read-only audit in `src/tree_policy.rs` still checks the leaf by pathname and reopens it, so a replacement can cause a symlink read or a FIFO wait.
Enforcement: a nonblocking no-follow open validated on the descriptor.
Reported by: convention-gates, cargo-integration, config-cli-startup.

## CARGO-018 - Tree policy edits the user's checkout under a lifetime set by convention

Sites: `src/tree_policy.rs`, `src/context.rs`, `src/lock/hold_protocol.rs`, `src/lock/mod.rs`, `src/main_parts/dispatch.rs`, `src/toolchain.rs`.
`HeldTree::activate` takes a path and policy with no lock capability. Worktree code registers the path separately and relies on declaration and drop order. In primary acquisition, edits happen before the capability is published. Watchdog restoration does its own active-hold lookup with a blocking mutex before its five-second wait starts, restores the toolchain first (the opposite of the normal guard), and suppresses thread-start failure and timeout. Editors, Git and other tools that don't take the hold can see or race the edits. A read-only checkout refuses at activation. Toolchain activation messages name only the basename. Pin restoration defects are in `bugs.md`.
Enforcement: prefer explicit toolchain selection and generated Cargo overrides under project state. For unavoidable edits, one transaction owner holding registration, restore and no-clobber authority, with fault tests.
Reported by: convention-gates, cargo-integration, lock, config-cli-startup, host-fs-output.

## CARGO-023 - Probe freshness and executable identity are checked at different times

Sites: `src/launch/probed.rs`, `src/main_parts/bootstrap.rs`.
The verifier compares build and probe files by open handle and names all three paths. Paired `run --with` and `serve --with` still build both sides before probing, the helper records no executable identity at runner handoff, and later snapshot execution and focused repeats open by path.
Enforcement: the helper records identity and digest from the executable it opens, in a versioned receipt.
Reported by: launch-and-install, test-runner.

## CARGO-025 - The launch helper implements host process policy by hand

Sites: `src/launch/helper_main.rs`, `src/launch/helper.rs`, `build.rs`.
It assumes Linux x86_64 or aarch64 ABIs, readable `/proc/self/exe`, bounded paths and cwd (4096 bytes), an executable filesystem under `HOME`, `/bin/sh`, and a glibc-style default `PATH` (`/bin:/usr/bin` when unset, cwd when empty). It has its own PATH search, `ENOEXEC` fallback and errno policy. It calls `getcwd` even when keeping cwd. The fixed arrays reserve about 66 MiB of address space. The platform gate and ELF check live apart, and the ELF test reads little-endian headers. Raw global scratch references rely on single-threaded call order. Helper write failures are ignored. `build.rs` compiles it with Cargo's `RUSTC` (or literal `rustc`) and fixed flags, bypassing wrappers, the target linker and encoded rustflags.
Enforcement: one supported-platform declaration, a host capability check before building, build-time ELF validation, cross-architecture process fixtures, and a declared helper toolchain contract.
Reported by: launch-and-install, cargo-integration, config-cli-startup, host-fs-output.

## CARGO-028 - Jobserver and ownership variables share string-level handling

Sites: `src/launch/probed.rs`, `src/serve.rs`, `src/process/spawn.rs`, `src/main_parts/bootstrap.rs`.
Direct launch discards probe jobserver strings and applies live values last. A peer takes live jobserver keys and pins ownership keys. Serve serialises the outer map for a detached supervisor. Nothing checks that the named descriptors or FIFO are still valid at exec. `freeze_env` stamps capability and cohort before the build, so build, probe and program carry the recorded cohort instead of being stamped at their own spawn, and `[cargo_env]` evaluation precedes that stamp. See also `hygiene-process.md` (child environment keys).
Enforcement: separate verified live jobserver handles, detachable environment and hold-bound data in the API.
Reported by: launch-and-install.

## CARGO-029 - Install guesses what Cargo published

Sites: `src/build_info.rs`, `src/runnables.rs`, `src/config_parts/parser.rs`, `docs/commands/run.md`.
`install_root` copies the nonempty `CARGO_INSTALL_ROOT` and `install.root` rules, then forces `--root` or skips stamping. `installable_bins` supplies lower and upper default-feature closures and refuses dependency-feature ambiguity. That ambiguity fails `--names` but only warns after a real install. Duplicate configured package entries are accepted and installed repeatedly. Each package's root is resolved inside the publication loop, `--locked` is decided from the conventional `Cargo.lock`, and `objcopy` and ELF errors appear after Cargo installs. A later failure leaves earlier binaries replaced, with no resume record.
Enforcement: consume the resolved install plan and Cargo's publication ledger, and preflight the whole plan before any publication.
Reported by: launch-and-install.

## CARGO-030 - Install stamping writes into Cargo's install tree

Sites: `src/build_info.rs`, `src/atomic_write.rs`.
Stamping creates PID/name scratch in Cargo's `bin`, runs `objcopy`, checks, chmods and renames, with no explicit sync, no binding to the file Cargo published, and no metadata contract. A killed process leaves scratch in another tool's directory.
Enforcement: a brokkr install staging area and a destination backend with explicit authority over the install root.
Reported by: launch-and-install, host-fs-output.

## CARGO-031 - Install copy steps: admission and transaction boundaries

Sites: `src/install_step/mod.rs`, `src/install_step/tree.rs`, `src/install_step/transaction.rs`, `src/install_step/registry.rs`, `src/config_parts/parser.rs`, `docs/commands/run.md`.
Config rejects absolute, `.` and `..` sources, but an intermediate symlink can take `copy.from` outside the project, and containment isn't rechecked after canonicalisation. Destinations follow symlinked parents and overlap guards compare pathnames. The registry owner is project name plus step name, so two checkouts collide and a rename creates a foreign claim. Recovery trusts stored roles, container names and fingerprints. Staging, fingerprinting and cleanup reopen by name, the no-follow-open check is written twice, and `Allocated` recovery has no recorded identity. `renameat2` and directory fsync are discovered during publication. `recover_all` warns and returns success, `same_dir` discards I/O errors, and some errors lack operation and path. Tree copy recurses with no bound. Settled claims stay after the destination is gone.
Enforcement: typed relative grants, descriptor-relative containment, validated journal records, a structured recovery report, and filesystem fault fixtures.
Reported by: launch-and-install.

## CARGO-034 - Companion binary discovery has several owners

Sites: `src/version_cmd.rs`, `src/guard.rs`, `src/fstrim.rs`, `src/cli/schema.rs`, Cargo targets.
Companion names now come from one manifest reader at compile time (a root build.rs hook is pending), and guard enrolment refuses a path Cargo's TOML cannot represent. Guard enrolment still edits Cargo home config while the effective wrapper depends on each invocation.
Enforcement: report effective wrapper selection.
Reported by: launch-and-install, config-cli-startup, results-server-and-stores, process-and-reservations.

## CARGO-035 - Passthrough is a live parallel launch implementation

Sites: `src/passthrough_cmd.rs`, `src/cli/schema.rs`, `src/main_parts/dispatch.rs`.
It has a CLI entry and dispatch caller, so it's live. It uses a release build or an inferred existing binary, runs it bare, has its own timing and output (raw milliseconds), resolves features for the host, and creates scratch eagerly. Its executable path goes through `display()`, and publication and clearing are separate through an optional guard.
Enforcement: keep its capabilities through the normal entry points in integration tests, then a module dependency rule keeping launch in one place.
Reported by: launch-and-install.

## CARGO-036 - Historical builds depend on today's host and checkout

Sites: `src/worktree.rs`, `docs/commands/run.md`, `docs/commands/serve.md`.
Worktree furnishing links live sibling checkouts and supports one-level-up dependency paths, reusing existing links. Untracked conventional lockfiles can be seeded from the live tree. Runner cwd moves to the live tree while recorded loader and manifest paths still reach the build tree. A serve keeps the executable while later builds or eviction can change a library it loads.
Enforcement: declare historical inputs, resolve actual roots before admission, and use leases or immutable runtime bundles.
Reported by: launch-and-install, worktree-clean-git-deps.

## CARGO-037 - Removable shapes in the build and launch code

Sites: `src/build.rs` (`project_info`), `src/runnables.rs`, `src/launch/mod.rs`, `src/run_invocation.rs`, `src/db/write.rs`, `src/cargo/metadata.rs`, `src/cargo_filter.rs`, `src/check_cmd/test_phase.rs`, `src/check_cmd/parallel.rs`, `src/check_cmd/selection.rs`, `src/check_cmd/prepare.rs`.
Every caller of `project_info` passes `Some(root)`. Production plain-run plans leave `sets` empty, so the inherit-mode overlay is unused in production. `run_invocation::capture` computes a raw arm key that the writer uses only as a presence check, and bootstrap builds a `RunInvocation` for every command and can reject one on old arm-key assumptions (see `hygiene-stores.md`). `CargoTarget::harness` has no reader. The optional `OwnerIndex` is `Some` only in tests. Several `dead_code` attributes are stale the other way. Dispatch has a fallback to budget one for an impossible non-parallel `LaneKind::Parallel`. The optional resolution request in the parallel repro allows a reduced `-p` reconstruction. Preparation hands a build to `lane()` through a mutable `pending` slot checked by label at runtime.
Enforcement: require an explicit root, typed plan modes, and owned handoff types (`ResolvedLane` to `BuiltLane` to `ListedLane`), and drop stale suppressions.
Reported by: launch-and-install, cargo-integration, check-orchestration.

## CARGO-039 - Phase and shape identity have parallel definitions

Sites: `src/check_cmd/check_plan.rs`, `src/check_cmd/phase.rs`, `src/check_cmd/selection.rs`, `src/test_runner/plan.rs`.
Planning, execution and audit share one phase schedule and the shape identities share compile fields. Audit presentation for unconfigured or inert hooks still differs from execution, which enters them for their log lines.
Enforcement: none beyond that presentation.
Reported by: check-orchestration, test-runner.

## CARGO-040 - Worktree link and container used as ownership records

Sites: `src/worktree.rs`.
Furnishing trusts an existing `.brokkr-target` and creates its destination. Discovery infers isolation from lexical position under the container. An old slot ignores a change in Cargo placement. The removal defect is in `bugs.md`.
Enforcement: a slot record with full identity and a verified allocation under a brokkr-owned cache root, with the link derived from it.
Reported by: worktree-clean-git-deps, cargo-integration.

## CARGO-041 - The worktree sibling-dependency resolver has its own manifest rules

Sites: `src/worktree.rs`, `src/deps/workspace_dep.rs`.
Path placement and link verification are in. The shared manifest reader in `src/manifest.rs` can block on a FIFO, the sibling-manifest Git inventory uses the capped capture so a large index can fail admission, Cargo config path overrides bypass the scan and a non-UTF-8 checkout name becomes `project`.
Enforcement: a nonblocking regular-file manifest reader and a streaming inventory.
Reported by: worktree-clean-git-deps.

## CARGO-043 - Worktree retention and removal depend on call order

Sites: `src/context.rs`, `src/worktree_record.rs`, `src/worktree.rs`, `src/reservations/mod.rs`, `docs/brokkr.toml.md`.
`create`, `purge_all`, `enforce` and `Store::touch` take no hold capability. The read-modify-write of `worktrees.toml` depends on the wrapper. Eviction ignores active-tree information when its lookup returns `None`. Removal deletes the target first, then calls Git under both reservation serial locks, and every Git error leads on to filesystem deletion, while the `git worktree prune` result is discarded. Retention runs only on a cut, per checkout, can skip dirty or unreadable slots forever, and has no byte budget. LRU uses wall seconds. Purging leaves bookkeeping behind.
Enforcement: a worktree manager with typed hold and use leases, a journalled removal, and bounded subprocesses outside the reservation lock.
Reported by: worktree-clean-git-deps, process-and-reservations, config-cli-startup.

## CARGO-046 - LFS admission speaks with more certainty than it has

Sites: `src/worktree_lfs.rs`.
Pointer recognition, the warning wording and its bounded escaped preview are fixed, and the 1,024-byte gate is kept deliberately (commented at the site). Still open: stored comparisons print the first pointer path verbatim (`src/bench/results/compare.rs`), stored paths can collapse distinct non-UTF-8 names, and a large `ls-tree` response can hit the shared 16 MiB capture cap (`src/output/child.rs`).
Enforcement: escape stored paths at render, and stream the NUL-framed inventory through the Git runner.
Reported by: worktree-clean-git-deps.

## CARGO-047 - Cleanup's ownership claims exceed its evidence

Sites: `reference/clean.md`, `src/clean/layout.rs`, `src/clean.rs`, `docs/commands/clean.md`.
Prefix matches claim any directory with a nonempty suffix. The retired library sweep accepts anything two levels under `scratch/library`. Legacy sibling slots are inferred from names. Pbfhogg's configured-input exclusion is lexical and covers only PBF and OSC, so an alias or case-folding filesystem defeats it. Pbfhogg scratch and worktrees go through the reservation gate, but rustflags, fixture and unification targets, hung snapshots, build snapshots and litehtml state are removed directly, though the docs describe run-artefact trees as gated. A real `--cargo` sweep runs first, and routine cleanup requires metadata, so a broken manifest blocks unrelated reclamation. The prose says clean runs in any project, but dispatch requires detection. Purge prints "removing" before knowing whether a lease prevents it, and several sweeps report a count without the root.
Enforcement: a dedicated brokkr cache root, a typed cleanup plan with a read-only planning pass, module-level mutation access, and independent step results.
Reported by: worktree-clean-git-deps, cargo-integration, process-and-reservations, visual-projects.

## CARGO-048 - The helper staging sweep drops errors

Sites: `src/launch/helper.rs`.
Maintenance now scans writer-owned recovery enumerators and reports partial and inaccessible directories; deletion under the hold and old-layout peer recovery are deliberate (commented in `src/maintenance.rs`). The helper's separate publication-time staging sweep still drops individual iterator and file-type errors.
Enforcement: report them through the same scan diagnostics.
Reported by: worktree-clean-git-deps, launch-and-install.

## CARGO-049 - fmt and wc leave runtime choices to callers

Sites: `src/main_parts/bootstrap.rs`, `src/runnables.rs`, `src/wc.rs`, `src/gremlins.rs`.
fmt keeps its conditional hold by design (commented), and wc streams and reports unreadable files once. wc follows symlinks, so a `.rs` link to a FIFO can block it, and non-UTF-8 names render with replacement characters.
Enforcement: a nonblocking regular-file open in wc.
Reported by: worktree-clean-git-deps.

## CARGO-050 - Deps graph projection has its own view of the host

Sites: `src/deps/mod.rs`, `src/cargo/metadata.rs`, `src/deps/duplicate_version.rs`, `src/deps/focus.rs`.
Full deps and focus share a target input defaulting to Cargo's configured compiler, and projection keeps undecided edges. There is no CLI target selection, no live Cargo differential coverage, and feature resolution stays one snapshot.
Enforcement: differential fixtures against Cargo.
Reported by: worktree-clean-git-deps, cargo-integration.

## CARGO-052 - Crit baselines can describe a different tree from the one measured

Sites: `src/crit_cmd/mod.rs`, `src/crit_cmd/discover.rs`, `src/crit_cmd/stamp.rs`, `src/worktree.rs`, `reference/crit.md`.
`crit` resolves the ref, or live HEAD and dirt, before locking, and the worktree path resolves it again. A ref moving in between labels one commit and measures another. Criterion writes each benchmark separately while brokkr replaces one global stamp per label, so a stamp can vouch for mixed data. Empty-run detection scans the whole store twice and treats a changed mtime as the only evidence of a rewrite. `stamps` and `.txt` are spelled in two places. The stamp captures ambient `RUSTFLAGS` and the rustc on PATH after the run, resolves a relative `CARGO_HOME` against brokkr's cwd, pairs ancestor configs by depth, and parses an empty or malformed stamp as valid. Crit echoes forwarded arguments and prints raw flags. Duplicate target names are pushed back to the operator, though the owning package is known. `artefacts::validate_test_id` is referenced with no implementation.
Enforcement: resolve a full commit once, a package/target-keyed store of immutable completed measurements, and versioned typed provenance captured from the effective launch.
Reported by: worktree-clean-git-deps, cargo-integration.

## CARGO-056 - Fixture lint state and isolation

Sites: `src/check_cmd/fixture_lint/mod.rs`, `src/check_cmd/fixture_lint/walk.rs`, `src/config_parts/parser.rs`, `src/check_cmd/phase.rs`, `src/atomic_write.rs`, `docs/brokkr.toml.conventions.md`.
Expectations, inventory and per-variant invocations are in and the rest is documented. Rollback state lives in memory, so a hard exit can strand an in-checkout seed, and `--commands` omits both the locked fixture and main-workspace metadata queries.
Enforcement: durable seed recovery and complete `--commands` output.
Reported by: convention-gates, cargo-integration, host-fs-output.