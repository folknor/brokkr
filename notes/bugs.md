# Bugs

Defects turned up by the hygiene hunt. Each entry says what the hunter traced; none has been verified.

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

## Check and test

## Convention gates

## Cargo integration and launch

## Lock, process and reservations

## Host and output

## Bench, stores and results

## Worktree, deps and crit

## Visual projects and datasets

## BUG-193 - Sluggrs font sampling cannot see what the renderer loaded

Sites: `src/sluggrs/inputs.rs`, `src/sluggrs/cmd.rs`.
The samples now share a cooperative five-minute budget and the renderer's `optional font skipped:` stderr lines veto a contradicting unavailable-font record. Still open: a renderer that skips a font both samples read and prints no line, or reads different bytes than they did, keeps the digest; and one syscall blocked on a hung filesystem is not interrupted. Both need the renderer receipt filed as sluggrs#5; the blocked syscall would otherwise need a supervised sampler process.
Reported by: BUG-193 spar (residue).

## BUG-211 - A queue hygiene line says waiter records are read to EOF

Sites: `notes/hygiene-process.md` (the queue order and liveness entry).
The line "Scans are unbounded and records are read to EOF" is stale for records: the queue opens a waiter record as a regular file and reads it through its descriptor up to a fixed cap (`read_record` in `src/lock/queue.rs`), and `reference/check-internals.md` says so. The line should drop the records clause or name the cap.
Reported by: BUG-201 scout (lateral).

## BUG-233 - A visual-store note says sluggrs output dimensions are not checked

Sites: `notes/hygiene-stores.md` (the litehtml layout contract entry, the sentence on the producer's viewport and sluggrs' output dimensions).
The sentence "neither the producer's viewport nor sluggrs' output dimensions are checked" is stale for sluggrs: the render path compares the decoded PNG size to the requested width and height and refuses a mismatch in `src/sluggrs/cmd.rs`. The sentence should name only the litehtml producer's viewport.
Reported by: BUG-193 scout (lateral).

## BUG-234 - The target preflight docs omit that a malformed Cargo build table refuses compiler selection

Sites: `docs/brokkr.toml.sweeps.md` (Target preflight), `src/target_platform.rs` (`build_setting`).
The preflight text lists the compiler precedence `RUSTC`, `CARGO_BUILD_RUSTC`, `build.rustc`, then `rustc`, but not that a `build` table or a compiler or wrapper key Cargo cannot decode refuses the sweep even when `RUSTC` is set. `reference/check-internals.md` states the refusal; the consumer-facing page does not.
Reported by: CARGO-060 scout (lateral).

## BUG-236 - A FIFO in brokkr.toml includes can stall startup

Sites: `src/config_parts/compose.rs` (`Walk::visit`).
The project config walker reads each include to EOF with `read_to_string` before checking its canonical identity. A FIFO with no writer can block startup, and a readable stream with no EOF can grow the read without limit. Canonical path tracking rejects cycles and repeated paths, but the recursive walk also has no depth budget for an acyclic chain. Any new limit must preserve the config contract or receive approval.
Reported by: config-cli-startup, resurfaced by the CARGO-003 scout (lateral).

## BUG-241 - The worktree build-directory todo describes the old pinning behavior

Sites: `notes/todo.md` (A `--commit` worktree shares a configured cargo build dir), `src/build_purpose/environment.rs` (`isolated_dir_env`, `worktree_env`), `reference/crit.md` (Worktree target isolation).
The todo says a plain worktree build leaves Cargo's configured intermediate build directory shared with the live checkout. The worktree environment now pins `CARGO_BUILD_BUILD_DIR` alongside `CARGO_TARGET_DIR` when the path is representable by Cargo's build-directory setting. Update the todo to reflect the pin and its remaining path limits.
Reported by: CARGO-040 scout (L1).

## BUG-242 - A corrupt worktree store produces two warnings on one cut

Sites: `src/context.rs` (worktree cut hook and post-cut bookkeeping), `src/worktree_record.rs` (`enforce`, `Store::touch`).
On a successful cut, retention and post-cut bookkeeping independently load `worktrees.toml` under the same hold. If the store fails to parse, retention warns and skips eviction. After the cut, bookkeeping reparses the same file and warns again about the same error. Report the shared read failure once while preserving the damaged file and allowing the requested cut.
Reported by: CARGO-043 scout (L4).

## BUG-243 - Env can report ordinary target placement inside a worktree when HOME is absent

Sites: `src/worktree.rs` (`slot_checkout`, `isolated_target_dir_with`), `src/env.rs` (`cmd_env`).
An unset or empty HOME prevents worktree container discovery. The slot lookup then returns the same result as for a confirmed ordinary checkout. When the conditional tree lock is unnecessary, `brokkr env` can proceed inside an existing slot and report the host override or that checkout's Cargo metadata target as if ordinary placement applied. Expose the unavailable worktree check in the report. The missing HOME already prevents locked builds and the locked stray scan.
Reported by: CARGO-040 scout (L5).
