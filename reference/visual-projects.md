# Visual projects

This page records how brokkr's litehtml-rs and sluggrs support is built: the
module layout, the shared visual engine and the per-project visual stores.
How the commands and config are used is in `docs/projects/litehtml.md`,
`docs/projects/sluggrs.md` and `docs/commands/visual.md`.

## Shared visual engine

`src/visual/` holds what both projects share:

- pixel comparison
- typed visual statuses
- the run engine
- database operations, including the versioned SQLite layer in
  `src/visual/db.rs`
- common command formatting

Run IDs use the shared UUID helpers in `src/uuid.rs`. The store checks
whether the eight-character report selector overlaps another run or an exact
legacy result ID. It prints the full ID if the selector overlaps or the
check fails. Element geometry comparison belongs to litehtml.

Both backends resolve pixel fuzz and ratchet tolerance through
`src/visual/policy.rs`. Exact configured IDs take precedence over prefixes
and retain their spelling as history keys and artifact directory names.
The six persisted statuses share one set of spellings. Litehtml computes
`STALE` when it displays a historical result for a different comparison.

Store version 6 records a structured reason on each new item error. The row
keys identify the run and item. The reason records the phase, path, and any
known exit code or signal. It holds at most 8 KiB of text. Older rows still
read without a reason. Live output and `report` render failures through
`VisualConsole`.

Litehtml store version 8 and sluggrs store version 7 assign each run a
sequence number. Migration ranks existing runs by timestamp and breaks
ties by rowid, preserving their order. Status and approval use the highest
eligible sequence even if the clock moves backwards.

Both scorers multiply counts by 100 before dividing. Inclusive limits and
improvement checks allow four times machine epsilon at the scale of the
operands to cover floating-point rounding.

Visual runs store the full commit ID. Both runners use
`visual_checkout_changed` to repeat the measurement check for a clean start.
`VisualDb::finish_run` records completion and any final dirt in one update.
The engine checks for a stop before each item and before finishing.
The store checks again after the checkout sample, just before the update.
Approval propagates Git status errors and checks `HEAD` on either side of
the cleanliness read. The measurement policy exempts config files.

Both backends check a fingerprint of the declared render and scoring inputs
at approval time. Litehtml also checks reference identity. Existing run
and approval records stay readable.

The common PNG decoder keeps one RGBA buffer per input and expands packed
samples in place. It preserves the byte representation used for approval
fingerprints for the previously supported 8-bit direct-color formats,
which include explicit alpha and ignore transparency metadata.

Each visual run owns a generation under `ProjectState::visual_runs`.
The artifact directory capability opens each component without following
directory symlinks. Both renderers receive paths through the held directory
descriptor. Shared generation setup, SQLite faults and interrupts end the
run. The item loop records setup, renderer and scoring failures as typed
item errors.

Brokkr checks artifact file types with nonblocking opens. Legacy Chrome
references may resolve leaf symlinks to regular files. Brokkr checks
reference sizes and reads bounded snapshots. Litehtml scores the same bytes
it checks against the Chrome marker, including after publication. For legacy
markers without digests, it validates the snapshot contents directly.
Brokkr resolves the HTML parent directory before passing the same path to
Chrome and the pipeline. A final symlink keeps its own directory as the
base for relative resources.
Both projects stream padded rows into an exclusively created `diff.png`
and remove partial diffs after write failures.

The sibling litehtml renderer owns the filenames emitted by its
`--output-dir` interface. The litehtml command adapter declares those names
once for verification and scoring. The sibling's CLI would need explicit
output file arguments to move naming authority entirely to brokkr.

Run generations self-ignore under the project state root. The source tree
may still contain legacy artifacts or portable sluggrs baselines. Clean
owns the generated run trees. Consumer ignore patterns may cover other
outputs written when the respective renderers run directly.

## litehtml modules

The litehtml code is split across these modules:

- **`src/litehtml/cmd.rs`**: command dispatch for visual runs and
  preprocessing.
- **`src/litehtml/runtime.rs`** owns toolchain selection, package validation,
  Chrome resolution and per-user cache inventory. The pnpm content store
  and its operation-lock directory share that cache root. A borrowed command hold
  covers the runtime's usable lifetime. Since every writer and reader takes
  that hold, separate package and browser locks would repeat serialization.
- **`src/litehtml/capture.js`**: the Puppeteer reference capture script,
  bundled into brokkr and materialized in brokkr's per-user runtime cache.
- **`src/litehtml/db.rs`**: the litehtml adapter for `MechanicalDb`.
- **`src/litehtml/inputs.rs`** fingerprints the declared render and scoring
  inputs used to validate a new approval.
- **`src/litehtml/reference.rs`**: the published Chrome reference: staged
  publication, the `chrome.meta.json` commit marker, and the width and
  identity checks.
- **`src/litehtml/compare.rs`**: element geometry comparison.
- **`scripts/litehtml-prepare/`**: Node.js fixture preprocessing (cheerio,
  image-size, pngjs and PostCSS) and the pinned Puppeteer dependency that
  reference capture uses. `prepare.js` handles the `prepare`, `extract` and
  `outline` subcommands. It edits styles through PostCSS and falls back to
  patterns for CSS that PostCSS refuses, since raw email often holds some.

Brokkr bundles `capture-policy.json` and `prepare-policy.json` beside their
scripts. Their defaults are part of the runtime cache key and appear in
`brokkr env --policies`. The `scripts/litehtml-prepare/` dependencies are
managed with pnpm (`package.json`, `pnpm-lock.yaml`). A Rust unit test parses
`INLINE_ELEMENTS` and checks that it covers every tag in `compare.rs`'s
`is_inline_tag`. The sibling litehtml-rs repository's pipeline keeps a
separate copy in `src/style.rs`. Update both copies when you add a tag.

The workspace override updates the archive reader used to unpack Chrome
while preserving Puppeteer's browser revision. The browser installer emits
a receipt only when the download and extraction promise resolves. Brokkr
checks it against the pinned executable, runs that executable's version
probe, and publishes a readiness marker. A later acquisition repairs a
missing marker or executable. [Puppeteer extraction issue](https://github.com/puppeteer/puppeteer/issues/15244).

The scorer uses the inline tag list as a proxy for rich-text folding on the
Chrome-only side. The pipeline omits folded descendants from its dump.
An emitted pipeline box with no Chrome path still counts as a mismatch.
The dumps lack the computed display styles needed to identify exactly which
Chrome-only boxes can fold.

The scorer keeps the complete offender list for `offenders.txt`. The
path tie-break gives each entry a unique rank, so the scorer sorts in place
without a stable sort's scratch allocation. The layout byte limit bounds
the source data for the indexes and the list.

The capture script reports its current phase on stderr, so a deadline
diagnostic can name where it stopped. Node starts Chrome in the supervised
process group and connects over the DevTools pipe using the pinned
Puppeteer's transport. The runtime resolves the pinned executable before
capture and passes it by path. Puppeteer supplies the default flags.
Chrome puts its profile in capture staging. The supervisor also
cleans up members of the group after Node exits. Descendants that leave the
group need a kernel scope for containment.

Capture enforces the layout byte limit before transferring the dump from
Chrome. Publication, digest verification and scoring also bound their
reads. Reference publication fills, validates and hashes each copy through
its file descriptor. The local reference store takes precedence over
fixture-tree references. When installing a legacy reference with no id,
brokkr reads the source in place and publishes its own stamped copy. The
first publication renames a complete directory from the run generation.
Later captures use the same opened reference directory for all three
replacements and the marker removal. The litehtml store retains a bounded
tail of successful capture
stderr with the run and fixture. `report` displays that tail beneath the
fixture row. Private phase markers are excluded from stream diagnostics.

The preprocessing commands stream UTF-8 chunks into Cheerio. They retain
the parsed tree for selector matching, ancestor lookups and CSS rewrites.
HTML publication uses byte paths when following symlink targets and staging
beside the resolved destination.

The `prepare` command lock serializes image cache writes. The script clears
interrupted staging files by their cache filename pattern on startup.
`validatePng` bounds the chunk count, palette and zlib output before the
`pngjs` decoder allocates per-row buffers. The decode covers the default
image of an animated PNG.

## litehtml visual store

The litehtml visual tables live in `.brokkr/litehtml-visual.db`, opened
through `src/sqlite_store.rs` ([SQLite store
lifecycle](measure-harness.md#sqlite-store-lifecycle)). brokkr never reads
the retired `.brokkr/results.db`. A store that once imported its historical
`mechanical_*` rows keeps them, and may hold result rows whose run rows are
absent, and a `brokkr_imports` table that nothing reads.

The `mechanical_runs.completed` column has three states:

- **NULL**: the row predates completion tracking, so its state is unknown.
- **0**: `insert_run` wrote the row and the fixture loop hasn't ended.
- **1**: `finish` stamped the run complete.

Readers treat only 0 as unfinished, so a SIGKILL needs no cleanup.

Store version 3 records the width each scored result was measured at and the
id of the Chrome reference it was scored against, and each approval's width.
Rows from before version 3 have neither and read as 800. That default is
exact, not a guess: the pipeline was never passed a width before then, so it
rendered at its default of 800, and every litehtml configuration until then
set 800 with no fixture override.

Litehtml store version 7 adds a nullable input digest to results and
approvals. Brokkr samples the declared inputs before capture or rendering
and again after rendering. A scored result gets a digest only when both
samples agree. Brokkr samples again at approval and copies the matching
digest to the approval alongside the scores, width and commit. A result
with no digest, older results included, approves with a NULL digest and no
input check, so stored results stay approvable without a fresh run; a run
whose input samples disagreed or could not be read lands in the same case.

The pipeline resolves its Ahem font from the build checkout. The digest
records the font's absence when the pipeline would fall back. The input
samples cover the files brokkr can identify from the invocation. A record
of system fonts and Chrome subresources used would come from the children.

Brokkr validates the whole approval batch before writing it in one SQLite
transaction. The width still governs whether a published approval applies
to a later score. A NULL digest on an older approval preserves its ratchet.

## sluggrs modules

The sluggrs code is split across these modules:

- **`src/sluggrs/cmd.rs`**: snapshot rendering, approval and status commands.
  It passes output and font paths as native arguments. The sluggrs snapshot
  example reads them with `args_os` and uses them as filesystem paths.
  Its approved-image path helper also defines git's measurement-cleanliness
  exemption. Git matches that layout relative to the resolved sluggrs
  project root when it lies within the checkout. A change to where approvals
  live goes through that helper.
- **`src/sluggrs/db.rs`**: the sluggrs adapter for its versioned snapshot
  store. Snapshot tables live in `.brokkr/sluggrs-visual.db`. Historical
  `snapshot_*` rows imported there once stay; nothing imports from the
  retired `.brokkr/results.db` any more.
- **`src/sluggrs/receipt.rs`** reads the renderer's receipt, bounded and
  only from a regular file, and checks it describes the request: version 1
  SHA-256, the snapshot ID and size, the adapter and backend stdout named,
  and one entry per font argument in argument order, a required font loaded
  and a loaded font carrying a digest. A non-UTF-8 font path cannot match.
- **`src/sluggrs/inputs.rs`** samples the SHA-256 of each font and
  fingerprints resolved dimensions, scoring settings, and for each ordered
  font its path bytes and the receipt's status and digest, only when every
  sample agrees with the receipt. It reads the files through the same paths passed to the
  renderer, but pins each path with `O_PATH` and reopens only a regular file
  for reading, under a `/proc` checked to be a procfs root, so a device,
  FIFO or socket at a font path, or behind a substitute `/proc`, is never
  opened for I/O and gives no fingerprint. A directory, or a lookup that fails on
  the path itself (missing, not a directory, denied search, a symlink loop,
  too long), is an unavailable font; any other failure, a procfs check or
  reopen failure included, withholds the fingerprint, so a font the sampler cannot read for
  lack of read permission is not approvable.

## sluggrs run and approval identity

The sluggrs store tracks batch completion and the output bytes behind each
decoded render. A new run starts with `completed = 0` and the runner sets it
to 1 after the snapshot loop. Latest-result queries skip unfinished runs.
Older runs retain NULL completion and remain visible in history and status.

Brokkr checks fixed-size requests against the decoder budget before launch.
It decodes the same bytes it hashes before scoring and verifies both PNG
dimensions even when no baseline exists.

Store version 5 records the input fingerprint if the renderer's receipt is
valid, brokkr's reads before and after the render agree, and each read
matches the receipt: the same SHA-256 for a font the renderer read, no
bytes where it could not. The fingerprint binds what the renderer loaded,
including an optional font it read but skipped for having no usable faces.
A missing or invalid receipt leaves the render scored, with a warning, but
unapprovable. The two reads share a five-minute sampling budget apart from
the renderer's limit, and approval's read gets its own. Running out
withholds the fingerprint rather than recording a font as unavailable. The
budget is checked after each open, metadata lookup and read, so one syscall
blocked on a hung filesystem is not interrupted. Approval rereads the run's
receipt, samples the fonts again and requires the same fingerprint and
output bytes from the latest eligible row. Rows from before receipts carry
an incompatible fingerprint or none and require a fresh render.

The renderer sends an adapter and backend in a JSON object on stdout. Brokkr
ignores unrelated lines and requires a single valid metadata object. It stores
the two fields with each decoded render and displays them in the run report.
The receipt must name the same adapter and backend; its vendor, device and
driver fields are not stored.

New baseline PNGs contain a version 2 text chunk that binds the full commit,
input fingerprint, snapshot ID and decoded pixels. Brokkr also reads version
1 chunks and legacy PNGs with a stored score. The 0% baseline takes effect
when brokkr renames the staged PNG into place. The file can travel with the
Git checkout independently of the local store. The fingerprint records
provenance, and the published PNG remains the comparison baseline across
config changes.

Brokkr stages every selected PNG before publishing any of them. Each stage
uses a private sibling file in the opened snapshot directory. The atomic
replacement refuses a symlink at the approved path. Each rename updates
one Git-visible path, so an interruption or write failure can leave a
prefix of the batch in place. Brokkr pins a legacy record to the previous
image's bytes before replacing that image. [Atomic file replacement](atomic-replacement.md).

After a successful rename, brokkr confirms publication in SQLite. A visual
run also confirms publication when it reads a PNG with a valid embedded
approval. If a reader misses the PNG and SQLite expects a baseline, brokkr
opens the path once more to cover a concurrent first publication.

Interruption before the first rename and deletion before either
confirmation can leave the same absent PNG and unconfirmed store. Brokkr
reports an absent baseline in both cases.
