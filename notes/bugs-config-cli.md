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
