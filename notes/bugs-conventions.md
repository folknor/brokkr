# Defects in the convention gates and source rewriting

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

These were found by reading the source while other findings were resolved. The
examples are cases derived from the code, not observed failures.

## CNV-024 - A background script check can read a file halfway through a gremlin repair

Reported from: work on repairing a filtered Cargo config.

`cmd_check` in `src/check_cmd/phase.rs` starts the `stage = "background"` script checks before the convention phases, and `--fix-gremlins` repairs files in the first of those. `TreeSnapshot::repair` in `src/scope/tree/repair.rs` writes in place, to keep hard links. It appends a marker that starts with a NUL byte, syncs, writes the new bytes, syncs, and then cuts the file. A Cargo process a background script runs can open a `Cargo.toml`, a source file or an unfiltered Cargo config inside that window. It reads invalid text and fails with an error about contents that are gone a moment later. A Cargo config with a filtered copy installed is not affected, since Cargo reads the copy.

It takes `--fix-gremlins`, a background script that reads the tree, and a fixable gremlin in a file it reads. The result is a false failure of the script, never a lost edit.

`docs/brokkr.toml.conventions.md`, under stage, does say that a background command must not depend on anything the convention phases write. With `--fix-gremlins` that is every scanned file, and the same section offers the stage for a gate that drives its own Cargo, which can't keep to it. Either start the background scripts once the repairs are done, or say on that page and under gremlins in `docs/commands/check.md` that the two don't mix.
