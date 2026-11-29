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

## CARGO-001 - Libdir probes and strip attribution still see another compiler view

Sites: `src/target_platform.rs` (`SweepTarget::resolve`, `host_libdir`), `src/cargo_config_strip/mod.rs` (`activate`), `src/rustflags.rs` (`target_triples_for_sink`).
Every host-triple and cfg question now goes through the wrapped chain; the libdir probes still ask the selected rustc directly, since Cargo never sends a standalone `--print target-libdir` and a sysroot-derived path misses `lib64` and relative layouts. A toolchain-switching wrapper can therefore make the install check refuse or pass for a toolchain Cargo does not build with, and hand the loader another toolchain's directory. `strip_rustflags` still reports no host rustflags source switch; restoring it needs the successfully moved before and after texts carried to `host_after_fresh_hold`, env rustflags precedence applied first, the comparison labelled as the implicit host build, and attribution given up when the edited file is reached through an ambiguous alias or reselected. Sweep cfg probes at planning use the declaration env, not keys a lane adds later. A `build.target` scalar is still split on commas, unlike Cargo.
Enforcement: a libdir answer from the chain Cargo runs (or a narrowed preflight claim), the strip attribution as above, and Cargo's scalar decoding.
Reported by: check-orchestration, test-runner, cargo-integration, launch-and-install, worktree-clean-git-deps; narrowed by the wrapped-probe rework.

## CARGO-068 - A sweep rustflags token holding 0x1f reaches rustc as two

Sites: `src/config_parts/parser.rs` (sweep `rustflags` validation), `src/rustflags.rs` (`RustflagsEnv::compose`).
Sweep validation accepts a token containing the 0x1f unit separator. Compose joins the encoded form with that separator, so Cargo decodes the token as two arguments, and rustc reads a different list from the one configured (`["-Lsomewhere\u001F-L", "--cfg=x"]` makes the cfg a search path). The cfg reading for rustdoc already marks this inexact and warns. Refusing the token at load is a config-contract change (a loading config would fail), though no such token can mean what it says.
Enforcement: a refusal at load or at compose, with the user's approval for the load-time form.
Reported by: the rustdoc cfg placement spar.

## CARGO-025 - The aarch64 launch helper is never run

Sites: `src/launch/helper_main.rs`.
The helper's aarch64 syscall numbers, `svc` conventions, `_start` and `fstat` layout are only compiled and ELF-checked, never executed: every real-helper test runs the gate host's architecture. The build-time check proves machine and static link, not ABI details.
Enforcement: an aarch64 lane (native or emulated) that runs the real-helper tests.
Reported by: launch-and-install, cargo-integration, config-cli-startup, host-fs-output.

## CARGO-031 - Install copy steps: no fault or mount fixtures

Sites: `src/install_step/fs.rs`, `src/install_step/tree.rs`, `src/install_step/transaction.rs`, `src/install_step/mod.rs`.
The descriptor walks, mount refusal, alias claim rules and journal validation have no fault or filesystem fixtures: no test injects a failing `renameat2`, fsync or `statx`, mounts inside a payload or container (needs mount privilege), or runs on a case-folding directory. Only the unprivileged paths are tested.
Enforcement: filesystem fault fixtures, and a privileged or user-namespace lane for the mount and case-fold cases.
Reported by: launch-and-install.

## CARGO-052 - Crit baselines can describe a different tree from the one measured

Sites: `src/crit_cmd/mod.rs` (`run`, `measure`), `src/git/tree_state.rs` (`for_measurement`), `src/worktree.rs` (lockfile seeding), `reference/crit.md` (Baseline naming, Toolchain pin and dirty check).
After the lock only HEAD is rechecked, so a source edit under the same HEAD during the lock wait is saved under the automatic commit label. A full dirt recheck after the lock is blocked by scope: the measurement status recognizes brokkr's toolchain move and filtered config only at fixed repository-relative paths, while tree policy edits the build directory, which can be a member below the Git root, so a legitimate locked edit there reads as dirt. The exemption should follow the paths the held edit owns. Separately, an automatic label promises the commit, but a `--commit` checkout can get a seeded or retained `Cargo.lock` after its pristine check, and the live tree's lockfile is not part of the stamp, so two runs of one commit can use different dependency resolutions under equal stamps.
Enforcement: tree-state exemptions keyed to the held edit's own paths, then a locked dirt recheck after preparation; a dependency-resolution reading in the stamp.
Reported by: worktree-clean-git-deps, cargo-integration; narrowed by the per-label store rewrite.


## CARGO-070 - Some lane launch decisions still read Cargo config apart from the lane's observation

Sites: `src/check_cmd/nextest_lane.rs` (`engine_cargo_configs`), `src/check_cmd/direct_runtime.rs` (`target_roots`), `src/build_purpose/environment.rs` (`check_target_base`), `src/check_cmd/prepare.rs` (inline direct build in `prepare_direct`).
The direct runtime's host libdir now comes from the lane's own config read. Still apart: the nextest engine rediscovers Cargo config for its runner and environment map after lane preflight; the direct runtime's target and build roots and shared-lane support placement ask Cargo metadata separately. An inline direct build uses the pre-build lane read for its launch `[env]`, runner and libdir, so a metadata or build-script edit of `build.rustc` before it builds can pair artifacts from one compiler with another's loader path; the prebuilt route refreshes after the build, this one does not. Enforcement: refresh the lane observation after an inline build, and feed the engine and placement reads from that observation.
Reported by: CARGO-001+PROC-025 residue scout (L5); narrowed by the shared lane libdir.
