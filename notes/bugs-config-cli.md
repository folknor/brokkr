# Defects in config, the CLI, startup and dispatch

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

These were found by reading the source while other work was done. The examples
are cases derived from the code, not observed failures.

## CFG-018 - Commands search for brokkr.toml again after detection

Reported from: work on loading the user-wide config once.

`run_program`, `run_serve`, `build_snapshot` and `run_clippy` in
`src/main_parts/bootstrap.rs` call `project::detect_roots()`, which searches
the working directory and its parent again, and so do `src/context.rs`,
`src/crit_cmd/mod.rs`, `src/lock_run.rs` and `src/lock_cmd.rs`. For the
commands that take the lock, some of these searches happen after the wait.

If detection found no config and a `brokkr.toml` appears in the parent
directory during the wait, such a command runs without that config but puts
its artifacts in the parent's `.brokkr`, while its lock record and run log use
the working directory. Dispatch and check's startup use
`project::unconfigured_roots()`, which does not search again.

## CFG-019 - A locked command queries cargo and rustup before the tree policy applies

Reported from: work on listing workspace metadata and package files from deps.

Dispatch takes the lock with no tree and applies the tree policy afterwards,
through `edit_tree`. Two queries run in between.

- Maintenance inside the acquisition calls `guard::warn_if_guard_stale`
  (`src/lock/hold_protocol.rs`), which builds a `CargoProbe` for the build
  root, and `target_platform::cargo_program` runs `rustup which cargo` there.
  With `disable_toolchain = true` and a pin that is not installed, rustup is
  asked under the pin. That fails, or may install the toolchain, depending on
  rustup's version and auto-install setting. The probe falls back to the
  `PATH` hit, so the visible harm is a wrong or missing guard warning.
- `stray::reap_after_lock` runs before `edit_tree` in `src/main_parts/dispatch.rs`.
  From inside a `--commit` worktree, `worktree::isolated_target_dir` can run
  `cargo metadata` in the checkout the worktree was cut from, under that
  checkout's own pin and Cargo config.

## CFG-020 - Unlocked Cargo readers recover a tree edit only when a config is found

Reported from: work on listing workspace metadata and package files from deps.

`install --names`, `env`, `fmt` and `deps --metadata` read Cargo without the
lock. Dispatch computes the tree to recover from `detection`, so an interrupted
tree policy edit is recovered only when a `brokkr.toml` is found. If a command
was killed while a checkout's Cargo config was moved aside, and the
`brokkr.toml` is removed afterwards, these commands run without that config.
With `build.target-dir` in it, `target_directory` in the answer is wrong.

## CFG-021 - The litehtml file commands resolve their operands against the project root

Reported from: work on the global `-C DIR` option.

`prepare`, `html-extract` and `outline` join their input and output operands to
the project root (`src/litehtml/cmd.rs`). Neither their help
(`src/cli/schema.rs`) nor `docs/commands/visual.md` says so. When
`brokkr.toml` is one level above the working directory, a relative operand
names a different file from the one the shell means: the input is reported
missing or another file is read, and the output is written beside the config.

It takes a litehtml checkout below its config directory.
