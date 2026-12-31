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

## CFG-019 - `brokkr env` in a worktree asks the live checkout under the live pin

Reported from: work on listing workspace metadata and package files from deps.

Run inside a worktree slot, `collect_project` in `src/env.rs` finds the target
root of the checkout the slot was cut from with its own bounded
`cargo metadata` there. That checkout's toolchain pin is in place, since the
tree policy edits only the slot. Every other such query goes through
`worktree::origin_target_root`, which names the toolchain rustup selects
without the pin.

With `disable_toolchain = true` and a pin that is not installed, the query
fails and `env` reports target storage as unavailable, or rustup installs the
toolchain, depending on its version and auto-install setting.

## CFG-022 - Several tables still size their columns by characters

Reported from: work on table widths in `src/output/table.rs`.

`src/output/table.rs` counts terminal cells. `src/bench/results/table.rs`,
`src/bench/results/compare.rs`, `src/hotpath_fmt.rs`,
`src/sidecar_fmt/compare.rs` and `src/man/render.rs` still use
`chars().count()`, so a wide or combining character in a cell misaligns the
columns after it.

It takes such a character in a printed value.
