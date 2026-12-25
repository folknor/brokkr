# Defects in how brokkr drives cargo and describes builds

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

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

## BLD-001 - Shared sweeps in a worktree slot discover one target directory and build in another

Reported from: cargo-build.

**High.** The worktree contract in `docs/commands/run.md` says a command inside a slot checks the slot link and builds using the constructed directory. The test environment contract in `docs/commands/check.test-lanes.md` says `BROKKR_TEST_BIN_DIR` points to the just-built support executables.

Take a valid slot cut from a normal repository root. Run a serial check there with a shared sweep, a support package, no explicit target directory and no ambient build target. Let the slot's constructed target be S. Cargo left to itself in the checkout would use T, for example a shared directory set in the user's Cargo config.

1. `src/cargo/metadata.rs::with_workspace_target` adds the slot pins to the workspace metadata query. `build::project_info` consequently reports S. The pins are local to the metadata callback.
2. `check_target_base` in `src/build_purpose/environment.rs` retains S. `resolve_sweep_env` uses it to export `BROKKR_TEST_BIN_DIR=S/debug`, but emits Cargo directory pins only inside `if let Some(dir) = isolated`. A shared sweep has no such directory. Worktree placement and sweep isolation are separate decisions.
3. `check_cmd/prepare/lane_env.rs::lane_env` merges that result with the sweep env. The support build in `check_cmd/support.rs` uses this environment and has no directory argument in this example. Cargo writes T/debug. The test can fail to find the executable or, worse, launch an existing S/debug copy from an earlier build. `support_fingerprint_with` hashes the path Cargo reported in T, so verifying that fingerprint cannot catch the discrepancy.

The diagnostic passes have the same split. A plain sweep in `run_one_diagnostic_cargo` gets no slot pins. In contrast, `BuildRecipe::new` explicitly consults worktree placement when there is no bench injection.

Carry the actual directory overrides alongside the metadata answer into every build of the lane. Resolve slot placement, sweep isolation and explicit overrides once, then derive scheduling keys, Cargo inputs and runtime paths from that result. Test with different S and T and an old support executable in S. Assert both the Cargo artifact path and the file reached through the test environment.

## BLD-002 - An ambient Cargo target leaves the serial lane looking in the host output directory

Reported from: cargo-build.

**High.** This breaks the same test environment contract in an ordinary checkout. On an x86_64 Linux host set `[build] target = "x86_64-unknown-linux-gnu"` in Cargo config. Leave the sweep's own `target` absent and use a legacy serial sweep with `build_packages`. An explicit Cargo build target adds the triple directory even when it equals the host.

`resolve_sweep_env` inserts the triple into the profile directory only for `sweep.target()`. Metadata supplies the target base. The support build inherits Cargo config and produces `TARGET/x86_64-unknown-linux-gnu/debug/tool`, while the harness gets `TARGET/debug`. A previous ordinary host build can supply a perfectly runnable stale tool there.

`CargoLaunchConfig::from_files` detects the ambient target. `serial_shim_fallback_with_config` uses that fact to turn off the shim, which still allows this lane to run. Direct lanes and complete profiles have refusals that limit their exposure. The fallback also disagrees with the narrower description "ambient non-host build target" in the test lane docs and `reference/check-internals.md`. It triggers on any presence, including the host triple.

Resolve the effective output triple for the support build, including `CARGO_BUILD_TARGET` and Cargo config. Validate the exported directory against the support artifact paths before launching tests. If several output directories exist, one environment variable cannot identify all of them. Exercise a configured host triple with and without a stale tool in the unqualified directory.

## BLD-003 - A failed recovery still admits a build with the toolchain disabled

Reported from: cargo-build.

**High.** Under `disable_toolchain`, `docs/brokkr.toml.md` promises that after disabling is turned off, brokkr restores a leftover pin before running the command.

Start with only `rust-toolchain.toml.brokkr-disabled` after an interrupted hold. Turn disabling off. Make the checkout root readable but unwritable to the invoking user, with writable build and state directories. The rename back can now fail with a permission error. `src/toolchain.rs::restore_pin` returns the error, `recover_fenced` collects it, and `recover` warns for each error and returns success. `src/tree_policy.rs::HeldTree::activate` therefore continues and can publish a hold with the pin missing. Rustup uses its fallback. A warning cannot make a green check apply to the project's selected compiler.

Separate pre-command recovery from best-effort cleanup during drop or watchdog exit. Attempt both restorations and propagate a failed required restore from activation. Test that the handler never starts when an original is missing and restoration fails, and that a later writable invocation can recover. Preserve the documented precedence of a recreated pin.

## BLD-004 - The build ledger writes through a linked state directory

Reported from: cargo-build.

**High.** `docs/commands/clean.md` requires every directory below project state to be real and writers to refuse a symlink anywhere on that chain. `src/clean/layout.rs::ProjectState::store_dir` explicitly covers links supplied by a checkout.

With a real `.brokkr` and `.brokkr/artifacts`, let the sibling `.brokkr/build-ledger` be a symlink to an existing directory. `src/runnables.rs` derives the ledger with `dir_beside`. `Ledger::open` reads through the link. On a compile with readable dep-info and stable executable generation, `Ledger::write` uses `create_dir_all`, `std::fs::write` and `rename` under that path. The baseline is published in the other directory and can replace a same-named record there. The checks in `snapshot_executable` inspect the artifacts chain only. No concurrent replacement is needed.

Make the ledger a named project store. Check its chain before reading and use the checked store creation and atomic publication facilities for writes. Keep a failed ledger operation visible as unavailable verification. A regression fixture should keep the sibling artifacts store valid and verify that the linked directory remains untouched across a compile.

## BLD-005 - Clippy can silently ignore an explicit environment override

Reported from: cargo-build.

**High.** `docs/commands/clippy.md` says `--env` wins over every other source, explicitly including the sweep's composed rustflags. There are two independent ways the apparent winner can lose.

- **Encoded flags.** Use a sweep with `rustflags = ['--cfg', 'hooks', '--check-cfg=cfg(mode, values("a"))']` and pass `--env 'RUSTFLAGS=--cfg probe'`. Even with an empty inherited environment, `composed_rustflags_env` calls `RustflagsEnv::process().compose` and the space in the last token forces `CARGO_ENCODED_RUSTFLAGS`. `run_one_diagnostic_cargo` calls `merged_env`, which only resolves equal keys. Both variables survive and Cargo reads the encoded sweep flags. Code behind `cfg(probe)` goes unchecked. An inherited encoded variable has the same precedence problem even without a space-bearing token.
- **Computed variables.** Set `[cargo_env] MODE = "printf configured"` and request `--env MODE=probe`. `check_cmd/activation.rs::resolve_sweeps` puts the CLI value in the sweep. `src/process/spawn.rs` sets the pairs on the command before `cargo_env::apply_unsetting`. `src/cargo_env.rs::prepare` then sets MODE to the computed value. A skipped conditional entry removes MODE altogether. The config conflict check looks for Cargo config definitions, so this collision passes through.

The first case needs precedence over a logical flag source, including removal of a shadowing encoded value. The second needs an explicit policy at the boundary between the two documented promises. Preserve mandatory evaluation and make an incompatible request visible if a computed input must remain authoritative. Test the final child environment and the observed cfg or build-script value, beyond asserting that the sweep map contains the CLI pair.

## BLD-006 - Install marks a clean nested build dirty for brokkr's own edits

Reported from: cargo-build.

**Medium.** The build stamp section of `docs/commands/run.md` exempts verified pin moves and Cargo config filtering. It also supports installing from a member directory.

In a clean repository with a tracked `crates/app/rust-toolchain.toml`, run install from `crates/app` under `disable_toolchain = true`. Tree policy moves the pin in the build directory. `cmd_install` calls `src/build_info.rs::sample` with the package directory. It resolves the Git top level, then passes only that top level to `TreeState::read_for_install`. In `src/git/tree_state.rs` this passes an empty edit prefix to `read_at_root`. The parser defers only root edit names for verification. The nested tracked deletion already counts as dirt when `for_install` asks for verified moves. The resulting section says `clean n` even if the saved pin matches HEAD exactly. The filtered member Cargo config has the same problem.

Pass the actual held build directory separately from the package used to locate the checkout. Derive its relative edit prefix when inside that checkout, as the measurement path already does. Keep the top-level status scope. Test the unchanged moved pin, a modified sidecar, and an unrelated tracked change elsewhere in the repository. Only the first should give a clean stamp.

## BLD-007 - A diagnostic launch error loses the command and its generated environment

Reported from: cargo-build, check-core.

**Medium.** `docs/commands/check.md` and `docs/commands/clippy.md` promise the failing command beside the error, including spawn failures. The command display names environment overrides so the operator can supply their values.

For an isolated rustflags sweep, `src/check_cmd/diagnostics.rs::run_one_diagnostic_cargo` constructs a command with `env_owned`, including the target pin, normally the intermediate directory pin and the composed flag variable. If `output::run_cargo` returns an error, `run_one_clippy` rebuilds the display from the initial args and only `sweep.env.keys()`. For a sweep with no explicit env that list is empty. A normal nonzero Cargo exit retains the full display. A launch failure on the same recipe loses all three names. The shape cannot tell the operator which flags variable was used.

Keep the prepared command display with the launch result on both paths. Test a failure after composition, for example a failing computed environment command, and compare the displayed override names with those on an ordinary failure.

From check-core:

The failures section promises each failing sweep's shape and command. `run_one_diagnostic_cargo` can propagate a spawn error before creating a SweepResult. `run_one_clippy` calls `Reporter::failed_invocation`, which does nothing for check, and the rustdoc closure has no equivalent. `diagnostic_job_error` adds a label and resolution, without the command. In default check output the earlier command went only to the log. On standalone Clippy, a package-mode replay with one clean and one linting package also loses the clean package's command. `command_after_success` runs only if the entire phase passed, and failure rendering selects only failed results. Keep each attempted command with its outcome and apply the reporter policy per invocation.

## BLD-008 - Text build failures can report zero errors and discard the actual cause

Reported from: cargo-build.

**Medium.** `src/cargo_filter.rs` promises raw fallback for unexplained build failures. `src/test_cmd/plan.rs::build_failed_report` relies on this reader for both captured builds, using `json-render-diagnostics` with the diagnostics on stderr.

Consider this stderr from a failed compilation with a warning and a compiler process that then died.

```text
warning: unused variable: x
 --> src/main.rs:2:9
error: could not compile `app` (bin "app")

Caused by:
  process didn't exit successfully: rustc ... (signal: 9, SIGKILL: kill)
```

`parse_clippy` removes the failure summary before grouping. The cause becomes a continuation of the warning. The warning projection keeps its location and discards the process failure. One warning makes `sorted.is_empty()` false, so the raw fallback never runs. The operator gets zero errors, one warning and BUILD FAILED. With no warning the summary alone would have triggered raw replay. A nonempty stream with no recognized header also disappears behind the generic empty message.

For a known failed build, retain raw stderr when no error survived, and preserve Cargo cause chains separately from compiler summaries. Test the stream above both with and without the warning and a wrapper-only stderr failure.

## BLD-009 - The build ledger searches quadratically and leaves temporary files

Reported from: cargo-build.

**Ledger cost and leftovers.** `Ledger::baseline` linearly searches the entire pre-build vector for each dep-info path. For N distinct paths in unchanged order this takes N(N+1)/2 path comparisons in addition to hashing. Index the first observation by path and retain the ordered output vector for reuse comparison. The per-PID temporary JSON created by `Ledger::write` also survives a failed rename or interrupted write. I found no ledger cleanup in the store inventory. The staged file can contain the entire dependency list.

## BLD-010 - An interrupted isolated-target allocation leaves an unmarked stage

Reported from: cargo-build.

**Interrupted cache allocation.** `src/isolated_target.rs::publish` writes `CACHEDIR.TAG` before the ownership marker. A stop between writes leaves a nonempty unmarked `.claim-*` that every clean keeps and reports. This is consistent with the ownership rule in `reference/clean.md`, although the comment saying a leftover stage is swept by the next clean overstates recovery. Creating the marker first and publishing only after both writes would shorten this window. Never infer ownership from the tag alone.

## BLD-011 - Reading a build stamp accepts a missing final newline

Reported from: cargo-build.

**Stamp format boundary.** `crates/build-stamp/src/lib.rs::file_stamp` uses the same optional-LF parser as the server identity line. An ELF section missing just its final LF reads as valid even though the install documentation specifies the LF and says malformed stamps are unreadable. Install's exact read-back check catches this during publication. The discrepancy is in later reads. Separate the two framing checks or document that readers accept both historical spellings.
