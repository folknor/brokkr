# Hygiene: bench, results server, stores, sidecar, visual projects and datasets

Findings from the hygiene hunt: values with more than one owner, and assumptions about the host. Sibling files: `hygiene-host.md`, `hygiene-cargo.md`, `hygiene-process.md`. Defects are in `bugs.md`. Nothing here has been verified.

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

## Bench

## STORE-002 - Bench preparation is reconstructed per mode

Sites: `src/bench/runner/mod.rs`, `src/bench/runner/rounds/mod.rs`, `src/bench/runner/host.rs`, `src/bench/runner/contract/mod.rs`, `src/bench/params.rs`, `src/bench/store/document.rs`.
Arms and rounds each arrange destination opening, input holds, serve refusal, preflight, digesting and the live-HEAD check. Arms drops the preflight `Since` cache and starts another, while rounds passes it on, and `since()` caches raw revision spellings, so a moving ref gives mode-dependent answers. The contract driver sequences the steps again. A `rustflags` splice is checked in arm validation, resolved again for planning, and again for the document, where `.ok().flatten()` turns an error into absent flags. The flag grammar also lives in store validation, which decodes Cargo's flag names separately. Free and `from` defaults are only partly checked at load, and a malformed pin survives until bound, then hashes the file before parsing the pin. The many-choices bind defect is in `bugs.md`.
Enforcement: one prepared invocation with real and virtual effects, parsed pins and resolved flags kept on the arm, revision identity resolved where the invocation freezes it, and one flags codec.
Reported by: bench.

## STORE-005 - Real and virtual hosts diverge on completion and capture

Sites: `src/bench/runner/preflight.rs`, `src/bench/runner/host.rs`, `src/bench/runner/contract/host.rs`, `src/bench/store/document.rs`, `src/bench/json.rs`, `src/bench/view.rs`, `src/bench/lua.rs`.
Each constructs results, classifies exec errors, names the program and disposes of leases separately. Contract responses model exits, signals and marker stops but can't drive deadline, borrow-release, invalid-report or over-budget paths. The contract host duplicates the one-component name rule, preview and tail slicing, spool names and hotpath status strings, and the capture vocabulary is spelled across the real host, Lua, store, SQL decoder and fixture host. A report is decoded once for Lua and again for storage. The store checks only that a capture is an object. The `2^53` boundary is spelled in TOML projection, both JSON conversions, Lua argv and `filesize`, config bounds and fixture decoding, and depth 64 is in both Lua and the store. The preflight and virtual hosts repeat refusals the Lua phase gate makes unreachable, and the measured supervisor gets a preview cap that binds nothing. Capture-status defects are in `bugs.md`.
Enforcement: a shared completion policy and capture status type, a fake supervisor and lease, named depth and byte policies with asserted relationships, and phase-specific host interfaces.
Reported by: bench.

## STORE-006 - The child deadline leaves the operation open-ended

Sites: `src/bench/lua.rs`, `src/bench/runner/host.rs`.
The watcher reports startup failure and wakes before join on unwind. Preparation, successive calls, a blocked host syscall and publication share no elapsed-time cap, and a pure Lua loop is bounded only by operator interruption, since dellingr charges it no cost.
Enforcement: opt-in VM fuel in dellingr.
Reported by: bench.

## STORE-008 - Pairing keys and document validity have several decoders

Sites: `src/bench/store/document.rs`, `src/bench/store/marks.rs`, `src/bench/results/compare.rs`, `src/bench/results/rounds.rs`, `src/bench/store/read.rs`, `src/bench/store/write.rs`, `src/bench/runner/stored_config.rs`, `src/bench/results/config_diff.rs`, `src/bench/results/annotations.rs`.
The writer builds four tagged JSON array layouts. Marks knows the name's position in each and rewrites reset wrappers recursively, comparison decodes the class separately, and listing extracts the tag. Unknown keys can stay opaque, render `(unknown)`, or miss a rename. Outcomes, endings, captures, marks and classes are spelled across Serde, SQL constraints, insert mappings, decoders, filters and renderers. Publication rejects deadline nanoseconds of a billion or more while the SQL decoder checks only `u32`. Cache preparation accepts any procedure string while reset validation refuses unknown ones. A half-present resolved-build column pair disappears on read. Config snapshots are written as sorted TOML, falling back to JSON and then an `unserializable` object, and comparison and annotations each decode the format, with annotations knowing the TOML library's private datetime key.
Enforcement: one versioned key codec with an explicit opaque historical case, one typed read and write codec, and a versioned snapshot type. Migration fingerprints already protect historical SQL.
Reported by: bench.

## STORE-009 - Bench host state assumes the lock and one clock

Sites: `src/bench/host_trace.rs`, `src/bench/runner/host.rs`, `src/process/identity.rs`, `src/host/cpu.rs`, `src/bench/cache.rs`.
The cursor has a lock-holding owner with typed outcomes, sampler failures reach the run log and the governor is recorded only when policies agree. Device attribution still needs a block device, timer evidence is the system timer's stamp, and a stacked filesystem can give `mincore` a different backing file from the one access-checked.
Enforcement: investigate stacked-filesystem warm evidence.
Reported by: bench, results-server-and-stores.

## Results server and wire

## STORE-014 - Proxy policy is ambient

Sites: `src/bench/remote.rs`, `src/bin/results_server/deploy.rs`.
Proxy policy is snapshotted and documented. A bare 4xx still counts as proof a forwarded write was unapplied, and direct, proxied and bypassed routes have no runtime coverage.
Enforcement: a typed transport proof and route tests.
Reported by: bench, results-server-and-stores.

## STORE-015 - Publication certainty rests on transport assumptions

Sites: `src/bench/publication.rs`, `src/bench/remote.rs`, `src/bench/store/wire.rs`, `docs/commands/bench.md`, `reference/bench-store.md`.
The 20 s read and 120 s publish windows decide whether a retry starts, but one exchange can take 330 s, and an uncertain publication can start one more exchange after the window, all with the global lock held. A non-200 whose body fails to read becomes an empty envelope, losing the cause. A bare 4xx counts as proved-unapplied. A 200 settles a write even with an unreadable body or the wrong variant, and the response protocol header isn't checked. There's no total encoded-document budget, so config, source, records, samples and schedule can exceed 256 MiB, which is discovered after measurement, and nothing is persisted for replay if the command then exits.
Enforcement: one typed transport-proof and retry state machine, a versioned acknowledgement tied to the UUID, a total document budget enforced during collection, and a brokkr-owned per-user outbox.
Reported by: bench, results-server-and-stores.

## STORE-016 - Query and response sizes are unbounded

Sites: `src/bench/remote.rs`, `src/bench/store/list.rs`, `src/bench/results/mod.rs`, `src/bin/results_server/http.rs`, `src/bench/store/marks.rs`, `src/db/query.rs`, `src/db/compare.rs`, `src/db/migrate.rs`, `src/history.rs`.
Client reads set the body limit to `u64::MAX`, error replies included. The server materialises and serialises entire replies. `--limit` applies after all UUIDs are selected. Comparison fetches every matching run with children before pairing, one round trip per run. Marks are replayed for selection and append. A worker keeps running a job after the caller's wait expires. Typed UUID lookup chunks by 250 with an unchecked number of extra binds and truncates after merging. Historical migrations collect whole tables. `history --all` builds all output in memory. `--param` flattens keys with commas so different collections can match one string. CLI prefix validation only rejects empty, while wire requests can omit filters.
Enforcement: row, byte and execution budgets on server operations, revision-pinned pagination, typed identifiers and prefixes in both backends, and a structured param filter.
Reported by: bench, results-server-and-stores, host-fs-output.

## STORE-018 - Store file ownership is cooperative

Sites: `src/bin/results_server/owner.rs`, `src/bench/store/schema.rs`, `src/bin/results_server/main.rs`, `reference/results-server.md`, `docs/results-server.md`.
Bind-first startup and the cooperative model are documented. The lock open can still block on a FIFO, and writable setup switches an unstamped foreign database to WAL before checking its tables.
Enforcement: a nonblocking regular-file lock open, and schema checks before WAL.
Reported by: bench, results-server-and-stores.

## Typed stores and history

## STORE-021 - SQLite lifecycle rules have two implementations

Sites: `src/db/store.rs`, `src/bench/store/schema.rs`, `src/db/migrate.rs`, `src/db/run_store.rs`, `src/history.rs`, `src/history_cmd.rs`, `src/visual/db.rs`.
Typed stores and the bench store each own the busy timeout, foreign keys, WAL, schema stamps, migration transactions and rollback. Bench verifies WAL, refuses negative versions and tests for an unstamped foreign schema. The typed helper only asks for WAL and accepts any version below its maximum, so a foreign DB with a plausible `user_version` can receive DDL. Neither stamps an application identity, and results has a litehtml-stamp exception. Typed `RunStore` and history use `Path::exists`, so an inaccessible path reads as no history. History resolves the data root twice and classifies "environmental" failures from English substrings, then skips recording. Bench provenance discards history errors. Both engines discard rollback failure. The visual opener can create, migrate or resume a legacy import, and the import materialises tables and inserts with foreign keys off. The read-only migration defect is in `bugs.md`.
Enforcement: shared connection and migration machinery with application identity, one open-existing result (absent, inaccessible, foreign, invalid), and an explicit write capability for migration.
Reported by: results-server-and-stores, visual-projects, worktree-clean-git-deps.

## STORE-022 - The two typed files have no common transaction

Sites: `src/db/run_store.rs`, `src/invalidate_cmd.rs`, `src/db/compare.rs`, `src/db/write.rs`, `src/db/sidecar.rs`.
A delete can commit results, fail on sidecar, stop partway through a set and never print the counts already committed. Other readers can see that partial state, and preview duplicates the eight-byte slicing and prints elapsed ms. Typed compare reads A, B and children independently. Results deletes legacy children by hand because early schemas lack cascade, sidecar keeps its own child list and alias deletion, and sidecar deletion counts summary rows, so metadata-only ids delete with a count of zero.
Enforcement: import typed history into one owned store, or a durable recovery record with defined reader snapshots. Schema coverage tests from the foreign-key graph.
Reported by: results-server-and-stores, worktree-clean-git-deps.

## STORE-028 - Results write roots can escape their owner

Sites: `src/clean/layout.rs`, `src/user_dirs.rs`, `src/db/run_store.rs`, `src/bin/results_server/owner.rs`.
A relative HOME can route history and bench writes into the checkout. Existing typed DB paths can be symlinks, so read-triggered migrations or forced deletion write elsewhere. No normal query writes to Cargo's cache or build output.
Enforcement: path-capability APIs with tests for symlinks and relative roots, with cross-root destinations requiring an explicit capability. See also `hygiene-host.md` (HOME).
Reported by: results-server-and-stores.

## Sidecar capture

## STORE-030 - The FIFO grammar and clock origin are ported by hand

Sites: `src/sidecar.rs`, `../pbfhogg/crates/library/src/sidecar.rs`, `../pbfhogg/crates/lib/src/debug.rs`, `../elivagar/crates/lib/src/telemetry/fifo.rs`, `../ratatoskr/crates/app/src/harness/mod.rs`, `docs/commands/measure.md`, `src/db/sidecar.rs`.
Pbfhogg's reader and brokkr each implement the 64-byte call id, 400-byte sealing name, terminal strings, drop count and record grammar. Pbfhogg's writer has its own copy of the limits, including the 512-byte atomic write. Elivagar uses `write_all` with per-OS `O_NONBLOCK` numbers. Ratatoskr uses `writeln!` with no line budget. Brokkr samples against boot time from before spawn, while elivagar stamps `Instant` since its first successful open and ratatoskr since harness start, so startup delay and suspend shift markers, and an early shift can sit wholly inside the legal range. The 10^15 us historical heuristic is an implicit migration assumption. The tag-channel defect is in `bugs.md`.
Enforcement: a small shared codec owning framing, names and single-write emission, shared byte fixtures, and a producer-reported clock identity. Producer sides filed as pbfhogg#85, elivagar#14 and ratatoskr#5.
Reported by: results-server-and-stores.

## STORE-032 - Sidecar sampling and FIFO lifetime

Sites: `src/sidecar.rs`, `src/sidecar/namespace.rs`, `src/clean.rs`.
The sampler now pins the child's process directory after a namespace check and counts skipped ticks, discovery needs the exclusive guard and reports an incomplete scan, unlink failures are logged and marker status is scoped per capture. Fifteen metric fields still record a missing or malformed value as zero, which needs a change to the stored sample shape and view arithmetic.
Enforcement: optional sample fields.
Reported by: results-server-and-stores, worktree-clean-git-deps.

## STORE-034 - Typed provenance opens historical paths on today's host

Sites: `src/sidecar_fmt.rs`, `src/preflight/digest.rs`.
Provenance now requires an absolute path, pins the inode, checks for a regular file, hashes up to 256 MiB within 2 s and reports the reason. Verification is still automatic because the provenance hook has no per-request option, a syscall already in progress can outlast the deadline, and provenance reads the full sample list of the selected run to compute its span even for `--markers`.
Enforcement: an opt-in verification flag on the request.
Reported by: results-server-and-stores.

## Visual projects

## STORE-036 - Visual approval omits inputs that determine the image

Sites: `src/git.rs`, `src/git/tree_state.rs`, `src/visual/engine.rs`, `src/visual_approve_cmd.rs`, `src/cli/schema.rs`, `docs/commands/visual.md`.
Runs store full commits, Git failures surface directly, batches resolve and deduplicate before writing and report a partial count, and new sluggrs approvals bind commit, pixels, dimensions, scoring and font inputs. Still open: litehtml has no render-input fingerprint and its batch is not one SQLite transaction; sluggrs publication across several Git-visible paths can leave a prefix; the bytes the child actually consumed and device identity have no producer receipt; a read-only status command can see the PNG and SQLite on opposite sides of a concurrent rename.
Enforcement: a litehtml input digest on scored results and approvals, and producer receipts.
Reported by: visual-projects.

## STORE-037 - Visual artifacts live in project fixture trees by convention

Sites: `src/litehtml/cmd.rs`, `src/sluggrs/cmd.rs`, `src/atomic_write.rs`, `../litehtml-rs/.gitignore`, `../sluggrs/.gitignore`.
Litehtml spells `fixtures`, `pipeline.png`, `pipeline.json`, `diff.png` and the offender path in deletion, checks, scoring, capture and diagnostics, and the sibling renderer owns two output names. Sluggrs shares its approved path but repeats `output.png`. Consumer ignore rules keep generated files out of commits. Directory symlinks can send operations outside the tree, and the staging and replacement paths resolve file symlinks. `exists()` turns inspection errors into absence. Stale-file removal and `offenders.txt` writes abort the run while per-fixture failures don't, removing an empty offender list discards permission errors, and failed capture stages survive until retry.
Enforcement: pipeline output, diffs, offenders and staging in a `ProjectState` generation directory, a brokkr reference store, directory capabilities, and typed run versus item failures.
Reported by: visual-projects.

## STORE-038 - Visual scoring policy and ids are resolved per backend

Sites: `src/config_parts/project_config/litehtml.rs`, `src/config_parts/project_config/sluggrs.rs`, `src/visual/status.rs`, `src/visual/compare.rs`, `src/visual/engine.rs`, `src/litehtml/cmd.rs`, `src/sluggrs/cmd.rs`, `src/visual/db.rs`.
Sluggrs now checks requested and decoded dimensions, and the approval guide describes PNG-first publication. Litehtml's viewport is unchecked because its producer sizes the PNG from layout width, so an equality check would reject valid renders, and renderer-side allocation limits live in the sibling tools.
Enforcement: a viewport receipt from litehtml-rs and capture, checked before publication.
Reported by: visual-projects.

## STORE-039 - The litehtml layout contract spans Rust, JS and the sibling

Sites: `src/litehtml/compare.rs`, `src/litehtml/capture.js`, `../litehtml-rs/src/style.rs`, `../litehtml-rs/src/lib.rs`, `src/litehtml/db.rs`, `src/config_parts/project_config/litehtml.rs`, `src/visual/compare.rs`.
The scorer and litehtml-rs have matching inline-tag sets today, and prepare adds `br` and `img`. The test checks the local superset by scraping JS and never runs the sibling. The DOM path delimiter, sibling indexing, JSON fields and precision are cross-process contracts. JS `Math.round` and Rust `round` disagree at negative halves, and the `0.05px` cutoff depends on Chrome's `0.1px` quantum. Width goes consistently to Chrome and the pipeline, but neither the producer's viewport nor sluggrs' output dimensions are checked, and the pixel comparator pads mismatched images into a plausible score. Viewport height, scale, fonts, media and browser build are inputs too. The `800px` historical fallback is a data-format fact.
Enforcement: a generated schema and vocabulary, producer-to-consumer golden cases, a producer receipt with dimension validation, and migration fixtures for the fallback. Producer side filed as litehtml-rs#2.
Reported by: visual-projects.

## STORE-042 - The Node runtime has spread install and launch policy

Sites: `src/litehtml/cmd.rs`, `scripts/litehtml-prepare/package.json`, `src/cli/visibility.rs`, `src/env.rs`, `src/clean.rs`, `src/user_dirs.rs`.
`PUPPETEER_CACHE_DIR` and `puppeteer` are restated by install, capture and the recovery command. Only package install sets `PUPPETEER_SKIP_DOWNLOAD`. Children inherit the environment, run in the project cwd and find `node` and `pnpm` on PATH. The cache key excludes Node, pnpm, platform, architecture and browser executable, and the package declares neither engines nor a pnpm version. The package and browser installers hold separate unbounded blocking locks across 600 s child runs. A ready marker plus a directory counts as installed, so a deleted browser causes repeated failures without repair. Failed cleanup is ignored. `html-extract` and `outline` use the cache without the global lock while `clean` can delete a stale key, and cache enumeration drops read errors. A relative HOME gives a relative cache path that Rust and Node resolve against different cwds. The pnpm content store is the ordinary user store.
Enforcement: one resolved Node and browser toolchain passed to every stage, a cache owner with per-key leases, deadlines and verified publication, and the pnpm store under a brokkr cache.
Reported by: visual-projects.

## STORE-043 - Visual child work is bounded per step only

Sites: `src/output/child.rs`, `src/litehtml/capture.js`, `scripts/litehtml-prepare/prepare.js`, `src/main_parts/dispatch.rs`, `src/litehtml/compare.rs`.
Litehtml children now have wall limits with phase attribution, image transfers a 120 s budget, layout dumps a 32 MiB cap, traversal explicit stacks, and the dead helpers are gone. Still open: capture keeps sandboxing off with scripts and network on (documented as a trusted-input boundary) and takes layout and screenshot separately; Puppeteer runs Chrome in its own process group, so a wedged Chrome can outlive the Node deadline; HTML parsing keeps the full DOM and offender ranking the full list; renderer-side limits and fidelity fixtures are missing.
Enforcement: same-frame capture, renderer-side limits in the sibling tools, and browser fidelity fixtures.
Reported by: visual-projects.

## Datasets

## STORE-045 - Dataset paths and identity have several owners

Sites: `src/datasets/status.rs`, `src/bench/view.rs`, `src/clean/layout.rs`, `src/config_parts/parser.rs`, `src/config_parts/schema.rs`, `src/bench/params.rs`, `../pbfhogg/crates/devkit/src/registry.rs`, `../pbfhogg/crates/devkit/src/selection.rs`, `docs/brokkr.toml.datasets.md`.
Inventory enumerates file kinds, the bench view walks raw TOML, and cleanup reconstructs PBF and OSC paths itself, including the `base` sentinel and an old OSC fallback. Brokkr accepts a whitespace-only file name and arbitrary OSC keys, while pbfhogg trims and needs canonical sequences. The `Bbox` invariant is split between a public parser and `FromStr`, and pbfhogg has its own with a different range policy. `path` and `xxh128` are independently optional, so a pin with no path loads and does nothing. "Under data" is only documentation. Inventory rehashes aliases, has no work budget, conflates unreadable with absent, and keeps only the first line of errors. Validation defects are in `bugs.md`.
Enforcement: one typed registry (file, tree, sequence, bounds and pin types) used by inventory, binding, cleanup and standalone consumers, with shared config fixtures. The devkit parser divergence is filed as pbfhogg#86.
Reported by: visual-projects.
