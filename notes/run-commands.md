# Run shortcuts, part 2: project commands under the brokkr lock

Plan for the next step of `brokkr run` shortcuts, plus a read-only scout report of elivagar's Node scripts, the first intended users. Nothing here is verified; the scout did not run anything. The codex sandbox cannot read sibling repositories, so this note carries what it needs.

## Relation to the redesign

Part 1 landed as `[bin.run.NAME]`, a flat alias that refuses a name colliding with a runnable target. `notes/bin-redesign.md` describes the fuller design this should converge on: `[program.NAME]` entries that are their own alias, own the profile and refuse a contradicting flag, carry per-subcommand `command.SUB` tables, win over a same-named bin with a warning at resolution, and are bypassed by `--bin NAME`. No project uses the part 1 spelling yet, so the next step may rename and reshape it freely. Arbitrary-command entries below should be a kind of program entry in that design, not a separate table.

## Why

Part 1 (in progress or landed) adds `[bin.run.NAME]` shortcuts in brokkr.toml: `bin` (required), `with` (optional peer) and `args` (optional leading program args), validated at config load against Cargo targets. `brokkr run NAME ARGS...` expands to the long `--with` form, every token after NAME passed to the program verbatim.

Part 2 lets a project declare an arbitrary command that runs under the brokkr global lock. The point is not Node: it is that a project can say "this command runs under the lock", for anything heavy. Today elivagar's oracle scripts run outside the lock. Some pin about 250% CPU for around ten minutes (user's observation; not documented in elivagar) while agents in other projects try to compile through brokkr, which is exactly the contention the lock exists to prevent. Running outside the lock also means:

- A gate can read a `.pmtiles` archive that a locked brokkr command is writing or replacing, and report a false verdict.
- Heavy load lands during measured benches.
- `brokkr lock` does not show them and `brokkr kill` does not reach them; no watchdog or deadline.
- No run log or history: nothing records which archive and commit a gate judged.
- The Node toolchain is whatever is on PATH.

## Intended design

User decisions so far:

- A shortcut may name an arbitrary command, not only a Cargo bin. It runs under the global lock with the usual child supervision (every spawn through `ChildPolicy`, so `brokkr kill` reaches the whole tree), run log and history.
- One generic entry is fine: a project may define a single command, say `node`, and pass the script name as an argument. Per-script entries are also allowed; the project chooses.

Design points to settle in implementation (recommendations, not decisions):

- `command` is an argv list, never a shell string.
- It runs with the project root as cwd, so relative script paths resolve the same everywhere. Note relative archive and `-o` arguments then resolve against the project root, not the caller's shell cwd; document it.
- Command shortcuts and Cargo-bin shortcuts share the `[bin.run.NAME]` namespace; an entry is one kind or the other, never both.
- Validation at load: nonempty argv, and the same name rules as part 1 (not colliding with a runnable target, nonempty, no leading hyphen). Whether to check that a relative program or script path exists at load is open.
- `--commit`, `--with-commit` and `--with` make no sense for a command entry; refuse them with a clear message (a worktree checkout would also lack untracked `node_modules`).
- The verdict is the exit status, recorded in history. A project-level distinction between GATE and ADVISORY, or a per-entry time limit or description shown in help, are possible later fields; new optional keys only, per the config contract.
- Output is passed through live as `run` does today; it is not captured with a cap the way `script_check` is.

## Existing models in brokkr

- `script_check` (docs/brokkr.toml.conventions.md) runs `sh -c COMMAND` from the code tree under `brokkr check`. Its verdict is an output sentinel (`expect`, `match`, `stream`); any numeric exit code is accepted, a signal-killed shell fails. Capture is capped at 1 MiB per stream, it has a ceiling (watchdog timeout) a ten-minute oracle would hit, and failure output is redacted. It is a check phase, not a standalone run with history, so it cannot express exit-status gates without a wrapper that prints a sentinel.
- `brokkr run` shortcuts (docs/commands/run.md, docs/brokkr.toml.md) from part 1, with the run log lines `[run] NAME finished after X (exit CODE)` and `[run] NAME interrupted`, currently built around a Cargo-built binary.
- `[cargo_env]` already runs a non-Cargo command (elivagar's `python3 scripts/source_identity.py`) as an environment provider.

Neither covers "arbitrary command, fixed cwd, exit-status verdict, run history".

## Scout report: elivagar's Node scripts

### Location and invocation

- All in `scripts/validate/` of elivagar, 18 scripts: earcut-oracle, ring-cap-census, boundary-line-oracle, line-edge-diff, feature-probe, winding-probe, layer-census, zoom-overlay, ring-grouping-oracle, validate, roundtrip, line-probe, seam-probe, line-hausdorff, svg-roi, tile-feature-diff, overlay-diff, overlay-rank.
- elivagar's AGENTS.md "Scripts" section: use brokkr for builds and benches, `crates/` for gate and devkit tooling, and run the Node oracles from `scripts/validate/` with dependencies installed by pnpm from its own lockfile. Each script's header comment is its manual. One bullet per script with usage and a GATE or ADVISORY tag; no `node` prefix shown.
- Existing invocations differ in cwd: `docs/guide/correctness.md` runs `node scripts/validate/earcut-oracle.mjs out.pmtiles all` from the repo root; `.coordinate-validation/gates.sh` does `cd scripts/validate` then `node earcut-oracle.mjs ...` through a `step` helper that logs output and records the exit code; `scripts/oracle_sweep.py` runs `node scripts/validate/earcut-oracle.mjs` from the root for nine layers serially, writes `notes/qa/oracle-<layer>-<suffix>.txt`, and exits 1 on any deviant layer or a feature-count delta over 2% (not mentioned in AGENTS.md).
- cwd is not actually required: no script uses `process.cwd()` or `import.meta.url` paths, and bare ESM imports resolve from the script's own directory, so `node scripts/validate/X.mjs` from the root works as long as `scripts/validate/node_modules` exists. Relative archive arguments still resolve against the cwd.
- Node version is not pinned: no `.nvmrc`, no `engines`, nothing in brokkr config. One locked package needs Node 22 or newer. Scripts use top-level await, `node:` imports and ESM. Node comes from PATH. Only ring-grouping-oracle and overlay-rank have a shebang, and most files are not executable, so always `node X.mjs`.

### Dependencies

- `scripts/validate/package.json`: private, `"type":"module"`, depends on `@mapbox/vector-tile`, `@mapbox/vtvalidate` (native build), `earcut`, `maplibre-gl`, `pbf`, `pmtiles`, `vt-pbf`.
- pnpm, lockfile v9 in `scripts/validate/pnpm-lock.yaml`; install is `pnpm install --frozen-lockfile` from that directory. `node_modules` there is gitignored and currently present.
- Deliberately a separate pnpm project from the root docs site (VitePress, pnpm 10): the root workspace file says the oracles are calibrated against specific maplibre-gl and vector-tile versions and a shared lockfile could silently invalidate that. `scripts/validate/pnpm-workspace.yaml` allowlists build scripts for vtvalidate and aws-sdk.
- `roundtrip.mjs` is broken against the pinned pbf 5 (expects a default export; pbf 5 exports `PbfReader` as a named class); AGENTS.md says so. overlay-rank, overlay-diff and svg-roi use only Node built-ins.
- elivagar's `.brokkr/` has `pnpm-cache`, `pnpm-data` and an empty `pnpm-runtime`; which brokkr code made them was not checked.

### Reads, writes, exit codes

- Read-only on archives. Most load the whole `.pmtiles` with `readFileSync`, so memory is at least the archive size; tile-feature-diff appears to read ranges. `--unique` deduplicates payloads.
- Archives come from elivagar's `brokkr run elivagar-devkit -- tilegen` and `ocean-build`. The devkit owns `data/tilegen/<dataset>-<variant>-<commit>.pmtiles` (with `archive` and `clean --archives --keep N`); the ocean artifact is `data/ocean-tiles.pmtiles`; bench iterations live in `data/scratch/bench-iterations/`. Scripts take plain paths, no dataset resolution.
- Writes: `zoom-overlay.mjs -o out.svg`; `ring-grouping-oracle.mjs FILE -o OUT` (mandatory, exactly three args); `roundtrip.mjs IN OUTDIR` writes gzip tiles (broken anyway). Everything else is stdout and stderr. Relative `-o` paths resolve against the cwd.
- overlay-diff, overlay-rank and svg-roi read SVGs from the corpus tool's `regress --overlay`.
- stdout is modest tables, except tile-feature-diff `--dump`, which can be large.
- Exit codes: 2 for usage error or missing archive (most scripts); 1 for gate failure (earcut-oracle, ring-cap-census, boundary-line-oracle where only duplicate categories gate, line-edge-diff). But several advisory probes also exit 1 for "tile not found" or "no layer", validate and roundtrip exit 1 on missing arguments, and roundtrip never sets a failing status. GATE versus ADVISORY is documentation only.
- ring-grouping-oracle always exits 0; its gate is a byte comparison of its dump against `brokkr run elivagar-corpus -- rings --file ARCHIVE -o DUMP`, done by hand and not automated. That gate is two runs plus a diff, which one shortcut cannot express.
- A missing `node_modules` fails at import with exit 1, indistinguishable from a gate failure by status alone.
- AGENTS.md says earcut-oracle is "run with `all`", but its default without a layer argument is `ocean` only, threshold 0.01.

### Resources

- Single-threaded: no worker_threads, child_process, spawn or parallelism APIs. CPU above one core would be V8 GC and compile threads and the libuv and zlib pools. No `--max-old-space-size` anywhere. A full Denmark archive is about 1.3M tiles and 1.77M polygon features. No timings documented in the scripts.
- No network access, no environment variable reads, no process spawning. Two oracles in parallel just double the load.

### elivagar's brokkr config today

- `brokkr.toml` includes `brokkr.d/checks.toml`, `lints.toml`, `benches.toml` and three host files; `[bin] default = "elivagar"`, `install = ["elivagar-cli"]`; `capture_env = ["ELIVAGAR*","MALLOC*"]`; `[cargo_env]` runs `python3 scripts/source_identity.py`.
- No reference to the `.mjs` scripts anywhere in its brokkr config. `lints.toml` has two Python `[[script_check]]` entries with sentinels plus textlints. `benches.toml` is all Lua script benches and says checking output belongs to the corpus gate and verify, and that custom commands live in-tree and run through `brokkr run`.
- No `[bin.run.*]` shortcuts yet.

### Other findings

- `.coordinate-validation/gates.sh` runs `brokkr check`, the corpus, the Node oracle and benches outside any lock, polls with sleep loops and edits a checkout's host toml with `sed -i`: the real-world example of the problem.
- `scripts/envrun.sh` exists because the Claude harness cannot allow `VAR=x brokkr ...`; a shortcut that sets its own environment would remove the need.
- `overnight.sh`, `overnight-logs/`, `.plans/` and `notes/qa/` show agents running oracles by hand with redirected logs. Several notes, reference pages and Rust comments mention the script paths; check them if scripts move.
- Argument shapes vary (positional, optional positional, `-o`, flags, comma-separated bbox), which the "everything after NAME goes to the program" rule already handles.
