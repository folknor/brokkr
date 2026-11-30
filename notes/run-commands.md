# Project commands under the brokkr lock

Named project commands are implemented as `[program.NAME]` entries. The
design for Cargo-backed entries is in `notes/bin-redesign.md`. The scout
report below records elivagar's Node scripts before adopting the feature.
It was based on reading their source and configs.

## Why

Elivagar's oracle scripts can pin about 250% CPU for around ten minutes,
according to an operator observation. Running a gate under the global lock
keeps it away from measured benches and prevents it from reading a PMTiles
archive while another locked command replaces it. The lock also makes the
command visible to `brokkr lock` and reachable by `brokkr kill`.

## Implemented contract

A named command declares its executable and fixed arguments as an argv list.
A project can declare a generic Node entry, or one entry per script.

```toml
[program.node]
command = ["node"]

[program.earcut-oracle]
command = ["node", "scripts/validate/earcut-oracle.mjs"]
```

Each configured `args` element and each token after the program name is
appended to that argv in order. Commands inherit the caller's environment
under the usual child policy, with the project root as cwd. Relative
executable, script, archive and output paths use that root. Bare executables
come from PATH. Loading config validates the argv shape and leaves lookup
and file existence to launch, so help works even before installing Node or
checking out the script.

Cargo program and command entries share one name space. An explicit program
name wins over a same-named bin in the live workspace, with a warning when
Cargo can discover the bin. `--bin NAME` bypasses the program. Cargo build
flags, including `--commit`, `--with-commit` and `--with`, are refused
before dispatching the command. A project with no Cargo workspace can use
command entries.

Dispatch holds the normal run lock and opens its run log. The child
supervisor forwards output through inherited streams, tracks the command's
process group and stops the remaining group on exit or interruption.
The command uses the standard runtime summary and history exit status.
There is no per-program deadline or gate versus advisory setting.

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
- The scout predates `[program.NAME]` and found no named programs.

### Other findings

- `.coordinate-validation/gates.sh` runs `brokkr check`, the corpus, the Node oracle and benches outside any lock, polls with sleep loops and edits a checkout's host toml with `sed -i`: the real-world example of the problem.
- `scripts/envrun.sh` exists because the Claude harness cannot allow `VAR=x brokkr ...`; a shortcut that sets its own environment would remove the need.
- `overnight.sh`, `overnight-logs/`, `.plans/` and `notes/qa/` show agents running oracles by hand with redirected logs. Several notes, reference pages and Rust comments mention the script paths; check them if scripts move.
- Argument shapes vary (positional, optional positional, `-o`, flags, comma-separated bbox), which the "everything after NAME goes to the program" rule already handles.
