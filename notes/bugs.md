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

## BUG-235 - The Cargo config residue note repeats three settled claims

Sites: `notes/todo.md` (Cargo config consumers: residues after the per-key merge), `src/cargo_env.rs`, `src/rustflags.rs`, `src/build_info.rs`.
The install conflict scan now checks the package config chain when it sees `cargo install --path`, covered by `an_install_package_config_conflicts`. The note describes `triple_source_live`, a helper absent from the current tree. Install-root discovery resolves the physical build cwd before it resolves Cargo home and walks the build and package chains. Review those three bullets against the current code and keep any surviving behavior under its current name.
Reported by: CARGO-003 scout (lateral).

## BUG-236 - A FIFO in brokkr.toml includes can stall startup

Sites: `src/config_parts/compose.rs` (`Walk::visit`).
The project config walker reads each include to EOF with `read_to_string` before checking its canonical identity. A FIFO with no writer can block startup, and a readable stream with no EOF can grow the read without limit. Canonical path tracking rejects cycles and repeated paths, but the recursive walk also has no depth budget for an acyclic chain. Any new limit must preserve the config contract or receive approval.
Reported by: config-cli-startup, resurfaced by the CARGO-003 scout (lateral).

## BUG-237 - The atomic replacement finding overstates the temporary file creation mode

Sites: `notes/hygiene-host.md` (HOST-018), `src/atomic_write.rs` (`Staged::write_new`).
HOST-018 says temp files start at `0666` less umask and receive their permission bits only at publication. Since `0d1ddb50`, a known explicit mode bounds creation to that mode masked with `0o666`, further narrowed by the umask. The `0o666` default still applies when no explicit mode is known. Qualify the note so it describes which paths still use the default.
Reported by: CARGO-030 scout (L2).

## BUG-238 - The worktree checkout-key todo names a removed helper

Sites: `notes/todo.md` (A worktree checkout key names the path as spelled), `src/worktree.rs` (`checkout_dirs_at`, `checkout_name`).
The todo cites `checkout_key`, which no longer exists. The behavior still holds: `checkout_dirs_at` hashes the canonical checkout path and calls `checkout_name` on the supplied spelling for the readable stem. Update the todo's pointer while preserving its observation about alias-keyed slots.
Reported by: CARGO-036 scout (L2).

## BUG-239 - The worktree interruption todo describes the old slot layout

Sites: `notes/todo.md` (Worktree has no Drop impl), `src/worktree.rs` (`Worktree::create`, `complete_at`).
The todo describes a checkout at `.brokkr/worktree/<hash>` and recovery as unconditional removal before creation. Slots now live under `~/.brokkr/worktrees`. An interrupted cut leaves a `.brokkr-cutting` marker, which prevents reuse as a complete slot. Stale replacement is subject to the dirty-worktree and active-serve checks. Update the mitigation in the todo to describe this behavior.
Reported by: CARGO-036 scout (L3).

## BUG-240 - A launch probe can hide a build-script warning that explains stale artifacts

Sites: `src/build.rs` (`BuiltArtifact::probe_on`), `src/launch/probed.rs` (`Probe::finish`, `require_fresh`).
A Cargo probe that exits successfully can still fail brokkr's freshness check. This path keeps warning replay quiet and passes only stdout to `Probe::finish`, so the refusal lacks any build-script warning from the probe's stderr. In brokkr#227 a warning named the missing source tree that caused repeated rebuilds. The build-script problem was fixed in elivagar. The remaining brokkr diagnostic gap is to surface the relevant warning on probe refusal while keeping accepted probes quiet.
Reported by: brokkr#227 closing discussion, resurfaced by the CARGO-036 scout (L7).
