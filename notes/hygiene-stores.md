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

## Results server and wire

## Typed stores and history

## Sidecar capture

## STORE-030 - Producers have not adopted the codec, and no stamp reports its clock

Sites: `crates/marker-fifo/src/lib.rs`, `../pbfhogg/crates/library/src/sidecar.rs`, `../pbfhogg/crates/lib/src/debug.rs`, `../elivagar/crates/lib/src/telemetry/fifo.rs`, `../ratatoskr/crates/app/src/harness/mod.rs`, `docs/commands/measure.md`.
The grammar now has one owner, `brokkr-marker-fifo` (wire version 1, frozen corpus, canonical encoder, single-write emit), which brokkr's reader uses. Producers still port it: pbfhogg's library reader and writer keep their own copies of the limits and grammar, elivagar tests its own bytes, and ratatoskr writes with `writeln!` on a blocking handle with no line budget and lets a marker name start `%`. Clocks still differ: elivagar stamps the boot clock since its procfs start, pbfhogg adds a monotonic `Instant` to a procfs age taken at open (so a suspend after open shifts it), ratatoskr counts `Instant` from main. An early shift can sit wholly inside the legal range, and nothing on the wire says which clock a stamp counts on.
Enforcement: producers depend on the codec or run its corpus (pbfhogg#85, elivagar#14, ratatoskr#5). A producer-reported clock identity is a `%!` extension line plus a reader that consumes it; it needs its semantics settled first (which clock and zero, fallbacks, which records it covers, descendants sharing the FIFO).
Reported by: results-server-and-stores.

## Visual projects

## STORE-036 - Visual approval omits inputs that determine the image

Sites: `src/git.rs`, `src/git/tree_state.rs`, `src/visual/engine.rs`, `src/visual_approve_cmd.rs`, `src/cli/schema.rs`, `docs/commands/visual.md`.
The dashboards' baseline reader now reopens a missing PNG once after SQLite confirms the baseline, so a status read no longer reports a false unmatched approval during a rename. A result with no input digest stays approvable, including results whose samples failed or disagreed, as `prepare_approval` in `src/litehtml/cmd.rs` records. Still open: neither renderer reports the bytes it consumed or its device identity, and sluggrs publishes each approved PNG by its own rename, so a failed batch can leave a prefix.
Enforcement: versioned producer receipts (litehtml-rs#2 and the sluggrs snapshot example), and a single published generation for sluggrs baselines.
Reported by: visual-projects.

## STORE-039 - The litehtml layout contract spans Rust, JS and the sibling

Sites: `src/litehtml/compare.rs`, `src/litehtml/capture.js`, `../litehtml-rs/src/style.rs`, `../litehtml-rs/src/lib.rs`, `src/litehtml/db.rs`, `src/config_parts/project_config/litehtml.rs`, `src/visual/compare.rs`.
The scorer and litehtml-rs have matching inline-tag sets today, and prepare adds `br` and `img`. The test checks the local superset by scraping JS and never runs the sibling. The DOM path delimiter, sibling indexing, JSON fields and precision are cross-process contracts. JS `Math.round` and Rust `round` disagree at negative halves, and the `0.05px` cutoff depends on Chrome's `0.1px` quantum. Width goes consistently to Chrome and the pipeline, but neither the producer's viewport nor sluggrs' output dimensions are checked, and the pixel comparator pads mismatched images into a plausible score. Viewport height, scale, fonts, media and browser build are inputs too. The `800px` historical fallback is a data-format fact.
Enforcement: a generated schema and vocabulary, producer-to-consumer golden cases, a producer receipt with dimension validation, and migration fixtures for the fallback. Producer side filed as litehtml-rs#2.
Reported by: visual-projects.

## STORE-043 - Visual child work is bounded per step only

Sites: `src/output/child.rs`, `src/litehtml/capture.js`, `scripts/litehtml-prepare/prepare.js`, `src/main_parts/dispatch.rs`, `src/litehtml/compare.rs`.
Capture now takes layout and body height in one evaluation followed at once by the screenshot, and Node now starts Chrome itself inside the supervised process group, so the deadline and interrupt reach the browser. The preprocessing scripts stream UTF-8 into Cheerio's parser. Still open: a Chrome descendant that detaches into its own group escapes that group. Layout and screenshot can still see different frames. Sandboxing stays off with scripts and network on, the documented trusted-input boundary. The parsed tree and the full offender ranking stay in memory. Renderer-side allocation limits live in litehtml-rs and sluggrs, and no browser fidelity fixtures exist. The launch uses `PipeTransport` from Puppeteer's exported internals, so a Puppeteer upgrade must recheck it.
Enforcement: a delegated kernel scope for capture, a chosen frame-control policy with fidelity fixtures, and producer limits in the sibling tools.
Reported by: visual-projects.
