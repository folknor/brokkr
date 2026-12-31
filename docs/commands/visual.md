# Visual reference testing

Visual reference testing is available in `project = "litehtml-rs"` and
`project = "sluggrs"`. Litehtml renders HTML fixtures and compares them
against Chrome captures; sluggrs renders snapshots and compares them against
approved PNGs. This page covers the commands, then the Chrome reference,
approvals and width, the pixel and element comparisons, the statuses, and
litehtml's fixture preprocessing commands.

All litehtml and sluggrs commands are top-level: there is no `brokkr
litehtml` or `brokkr sluggrs` namespace. The shared visual testing commands
(`visual`, `list`, `approve`, `report`, `visual-status`) dispatch to litehtml
or sluggrs based on the detected project. The generic cargo single-test
runner is `brokkr test` (`brokkr man test`), not a visual command.

`visual`, `approve`, `prepare`, `html-extract` and `outline` hold the global
command lock for their runs. `list`, `report` and `visual-status` read without
taking the lock.

If Chrome reference capture or sluggrs approval reports a busy staging file,
retry the command after the writer exits. A retry can reclaim a staging file
left by an interrupted write.

For project-specific fixture conventions, the prepare pipeline and each
project's config block, see `brokkr man litehtml` and `brokkr man sluggrs`.
Bare `brokkr man` lists each only in its own project, but both open by name
in either tree.

## visual

`visual [ID] [--suite S] [--all] [--recapture]` runs visual fixtures. brokkr
builds the pipeline binary and compares its output against the reference:

- **Litehtml**: against Chrome reference artifacts, as a pixel diff plus an
  element match comparison.
- **Sluggrs**: against approved PNGs, as a pixel diff.

Give exactly one selector: an ID, `--suite` or `--all`. Combining them is
refused rather than letting one silently win. `--suite` and `--recapture`
are litehtml-only and refused on sluggrs.

The build and the run's commit stamp use the code tree (cwd), so the
one-level-up layout builds and describes the checkout, not the config dir.
Fixtures, snapshots and visual history stay under the config dir. Litehtml
and sluggrs keep separate versioned stores, `.brokkr/litehtml-visual.db` and
`.brokkr/sluggrs-visual.db`. A query reads a store on an older schema
through a private in-memory copy, and never writes it.

A litehtml fixture whose Chrome reference isn't usable at the width it
renders at (see Chrome reference) is captured automatically only while it has
no approval, which is its first run. Once it has any approval, even one
measured at another width, an unusable reference is an `ERROR` naming the
fix: restore the reference, or `--recapture`. The approved numbers were
measured against the reference that is there, and recapturing it silently
would swap the baseline's ground truth.

Each run writes into `.brokkr/litehtml-runs/RUN/ID/` or
`.brokkr/sluggrs-runs/RUN/ID/`, where `RUN` is the full run UUID. Look there
for the renderer output and `diff.png`. A missing or unreadable output
produces an `ERROR` for that item. A failure to open the shared run
directory or write a database result ends the command.

A capture, pipeline or comparison failure is one `ERROR` row with the reason
printed, and the run continues with the next fixture. That includes a
failure to install the capture's script dependencies or Chrome for a
fixture's first capture. `--recapture` installs them once before the run
starts, and a failure there ends the command before any fixture runs.
Litehtml checks that the configured HTML path exists before each fixture's
capture. An absent or uninspectable path produces a fixture `ERROR`.
Paths passed to litehtml's renderer and scripts must be valid UTF-8.

A sluggrs renderer has a 30-minute wall limit per snapshot, and a timeout
records one `ERROR` row. An incomplete capture of its stdout or stderr also
records one `ERROR` row. See `brokkr man litehtml` for the litehtml child
limits. Brokkr prints the reason for each item failure and stores it with
the row for `report`. A failed child that exits or is killed by a signal
includes bounded tails of its available diagnostic streams.

Brokkr and the sluggrs snapshot renderer preserve the filesystem bytes of
output and font paths, including names that contain non-UTF-8 bytes.

### Completion

Both projects record whether a visual run finished. At the end of the
subject loop, brokkr rechecks any checkout that started clean. If the
checkout has changed or brokkr cannot verify it, the completed run is
recorded as dirty. Failed scores still allow completion. An interrupted
or aborted run never gets the stamp.

On an unstamped run, `report` prints an `INCOMPLETE RUN` line above the
partial rows, which are kept for diagnosis. `visual-status` and `approve`
ignore its rows, so partial numbers are never the "last run". For runs that
predate completion tracking, `report` shows unknown completion and
`visual-status` and `approve` still consider their rows as the latest result.

### Capture

Litehtml captures with a bundled Puppeteer script, which awaits
`document.fonts.ready` after load. `networkidle0` doesn't cover data-URI
`@font-face` decoding, and measuring before Ahem is active captures
fallback-font geometry. Brokkr requests a full-page screenshot immediately
after reading the layout at the same viewport. Layout and screenshot use
separate browser operations, so a fixture can change between them.
Brokkr runs Chrome in the capture script's process group. The capture
deadline stops that group. The script waits for Chrome to exit before
writing the capture files.

Chrome runs the fixture's scripts and can request network resources, and
capture runs it with sandboxing disabled, so capture fixtures only you
trust.

Each capture writes a `chrome.meta.json` sidecar: browser and Puppeteer
version, viewport and timestamp. A silent Chrome update is then attributable,
rather than looking like drift across all fixtures at once. brokkr adds the
reference id to the sidecar and uses it as the reference's commit marker
(see Chrome reference).

Brokkr installs and verifies the pinned Puppeteer runtime before capture.
See `brokkr man litehtml` for runtime requirements and cache repair.

## list

`list` shows the configured fixtures with their tags, expected outcome and
approval state.

## approve

`approve ID... | --all` records the current divergence as the accepted
baseline. Run `visual`, look at the images, approve the good ones and commit
the baselines once. Give IDs or `--all`. Brokkr resolves every ID before
writing an approval and handles repeated IDs or prefixes for the same item
once.

Both projects need a completed render to approve a baseline.

- **Litehtml** needs both a pixel and an element score. Brokkr validates the
  selected results and records the whole batch in one SQLite transaction.
- **Sluggrs** accepts `NO_BASELINE` and scored results. It checks the bytes
  of `output.png` and the render's inputs before staging every selected
  image. Each rename publishes the pixels and the embedded 0% baseline
  together. Brokkr confirms each publication in the local store after its
  rename. If a failure leaves part of the batch in place, brokkr reports how
  many approvals it published.

`approve` requires a clean git tree under the measurement policy. That
policy exempts untracked `.brokkr/` state, prose, the root and included
config files, and sluggrs approval images and their staging files under the
resolved sluggrs project directory. You can
approve several sluggrs images before committing them.

The latest eligible result must come from a run recorded as clean at the
current checkout's full commit ID. Rerun `visual` before approving if the
checkout moved, the original run was dirty or it recorded an abbreviated
commit. Existing approvals continue to apply.

Litehtml also requires that result to be the comparison a run would make
now. It must be measured at the width the fixture renders at, and scored
against the Chrome reference published now (see Approvals and width).
Rerun `visual` if the recorded render inputs differ from the current inputs.
A result without a fingerprint, such as one scored before brokkr recorded
them, approves as before, without that check. Brokkr checks the configured
HTML path and its contents, the resolved width and mode, the presence and contents of
the pipeline's Ahem font in Ahem mode, and the effective scoring settings.

For sluggrs, rerun `visual` if the requested dimensions, comparison
settings, or ordered font paths and file contents changed since the render.
The inputs come from the receipt the renderer writes beside its PNG, which
says for each font whether it loaded and the SHA-256 of the bytes it read.
A render without a valid receipt is still scored, with a warning, but
cannot be approved. Neither can one whose fonts brokkr could not verify
against the receipt: fonts that took longer than five minutes to read, a
font brokkr read with other bytes than the renderer, or an optional font
the renderer skipped as unreadable when brokkr read it, or the reverse.
Rerun results scored before brokkr read receipts before approving them.

## report

`report RUN_ID` shows the run's commit, dirty-tree flag, and recorded results.
Use the full ID or a unique prefix. `visual` prints the first eight
characters when they identify the run, and the full ID otherwise. If a
prefix becomes ambiguous, retry with the full run ID.

A run with zero rows still shows its metadata and completion diagnostic.
Litehtml also shows the width and reference ID for each scored fixture.
Older scored rows show 800px and an unrecorded reference. Both projects show
stored reasons beneath failed rows. Litehtml also shows any retained stderr
from a successful Chrome capture beneath its fixture's row.

## visual-status

`visual-status` is a dashboard of all fixtures: the approved baseline
against the last run, the delta and improvements.

Litehtml shows a delta only when the approval, the last run and the
fixture's current width agree. An approval measured at another width shows
that width, and a scored last run at another width shows as `STALE` with its
width. A scored last run at the current width is also `STALE` whenever
`approve` would refuse it for its reference:

- it records no reference
- the reference was replaced since
- the reference isn't usable
- the published reference can't be read

An `ERROR` last run records no width and is shown as it is.

## Chrome reference

In litehtml, a fixture's reference consists of `chrome.png`, `chrome.json`
and `chrome.meta.json` in `.brokkr/litehtml-references/ID/`. If that directory
is absent, brokkr reads any existing reference in `fixtures/ID/`.
A run requires a usable reference whose recorded viewport width matches
the fixture's `viewport_width`. See `brokkr man litehtml` for the width setting.

brokkr renders the pipeline at that same width. The pixel diff pads the
smaller image, so mismatched viewports could otherwise produce a score.

Brokkr captures in the fixture's run directory and clears the capture
staging after the attempt. It copies the replacement files into private
staging files beside their destinations. It checks the viewport width, decodes the PNG and validates the layout before removing the
published sidecar. It then replaces the PNG and layout and installs the new
sidecar last. Replacements carry over the existing regular files' permission
bits, and new files get the directory's ordinary creation permissions.

The sidecar is the commit marker. It records a fresh reference id and
digests of both artifacts, so editing either artifact invalidates the
reference. If publication stops after removing the sidecar, you need to
restore the reference or recapture it. `visual-status` can also observe this
interval during an active publication.

Older sidecars without digests remain usable if their artifacts validate.
Capturing again records digests. A usable sidecar without a reference id
is copied into the reference store with an id and digests on the fixture's
next run. An id field must be a nonempty string. The sidecar and both artifacts must resolve to
regular files. The sidecar can be up to 1 MiB, as read and as brokkr
rewrites it; a larger one is unusable, and adding an id to one that would
outgrow the limit fails before the published sidecar is touched.

## Approvals and width

In litehtml, each scored result records the width it was measured at and the
id of the reference it was scored against, and each approval records the
width its result was measured at. Rows from before these were recorded read
as 800, which is what every one of them measured (see `brokkr man
litehtml`).

An approval ratchets scores at its recorded width, including when the HTML
or other input is edited and when the approval predates input fingerprints.
With a usable reference at a different width, the fixture scores as
unapproved (`PASS`, `FAIL_THRESHOLD` or `EXPECTED_FAIL`). The run prints a
note naming the approved width.

So a fixture moved from 800 to 720 runs `ERROR` until `--recapture`, since
its reference is at 800 and it has an approval. It then scores unapproved at
720 until you approve a 720 result. A fixture keeps one approval, so
approving at 720 replaces the 800 one. If the fixture moves back before
that, the 800 approval applies again once an 800 reference is captured.

`approve` refuses a latest result in these cases:

- it was measured at another width than the fixture renders at
- it doesn't record its reference
- its reference is no longer the published one, for example after an
  interrupted `--recapture` run, which leaves the earlier run's result as the
  latest while the reference it was scored against has been replaced

An explicit `--recapture` at the same width keeps the approval. It is the
documented, deliberate swap of the ground truth, and the approval then
ratchets scores against the new reference after the absolute threshold
checks. Use `visual-status` to see how the new comparison scored against
the prior baseline. Approve the new run to update the baseline.

Keying approvals by reference instead would leave every recaptured fixture
unapproved, hiding that movement. Use `--recapture` to replace a reference
under an approval. Brokkr checks the recorded artifact digests when it
reads a reference. Older references without digests get content validation.

## Pixel comparison

Both subjects pad the two PNGs with white to the larger width and height.
A sluggrs render must produce the requested width and height before brokkr
compares it with the approved PNG. Older approved images can have different
dimensions and participate in the padded comparison.

A pixel counts as different when any R, G or B channel differs by more
than `pixel_fuzz_percent` (default 5) percent of 255, rounded to the
nearest step (13 at the default). Alpha is not compared. The pixel score
is the share of differing pixels, and `diff.png` marks them red.

Brokkr reads the PNG's default image as 8-bit red, green, blue and alpha
(RGBA) pixels. It expands indexed and low-bit-depth images and uses the
high byte of 16-bit samples. Each PNG file can be up to 128 MiB. Each input
and the padded canvas can have up to 65,536 pixels per edge and 16,777,216
pixels in total (64 MiB of RGBA). An image or canvas over its limit produces
a fixture or snapshot `ERROR`. Sluggrs checks these dimension limits before
launching the renderer and reports a mismatched output size as `ERROR`.
Each PNG input must resolve to a regular file.

## Element comparison

In litehtml, `compare_elements` joins the pipeline and Chrome layout dumps by
dom path, such as `html>body[0]>div[2]`. Both sides use the same convention,
and the matcher is not positional. The scoring is designed to be honest
rather than flattering:

- **Parent-relative positions**: brokkr compares x and y relative to the
  parent's box when the parent resolves in both dumps; roots and orphaned
  elements fall back to absolute. Cumulative document drift then cancels out
  instead of failing every element below the drift point.
  Integer-versus-fractional line-height rounding accumulates about 6px over
  a 10,000px email, for example. The position tolerance
  (`[litehtml] position_tolerance`, default 2px) means "sits wrong inside its
  parent". Sizes (`size_tolerance`, default 5px) are always absolute.
- **`head` is filtered from both sides**: the `head` element and its
  subtree, matched by whole path segment, so `thead` is scored.
- **Both dumps are required**. Each must resolve to a regular file, contain
  unique, nonempty paths and numeric `x`, `y`, `w` and `h` values, and be
  at most 32 MiB. An invalid or oversized dump or a comparison with no
  scorable boxes yields `ERROR`.
- **`br` is filtered from both sides**: Chrome emits `br` boxes, and the
  pipeline folds line breaks into rich-text leaves and never will emit them.
- **Chrome-only boxes on inline tags leave the denominator** as possible
  rich-text folds.
- **Zero-height reference elements are skipped**: empty `tbody` and `tr`
  differ only in an invisible convention (Chrome: container width at h=0;
  pipeline: 0x0). They still anchor their children's frames.
- **Pipeline-only boxes count against the score** when their height is
  nonzero at the dump's precision. Missing non-inline Chrome boxes also
  count against the score.

Chrome captures visible inline elements. The pipeline can fold inline tags
such as `span`, `a` and `b` into rich-text leaves. The dumps give brokkr the
tags and paths, so brokkr uses the tag to identify possible folds among
Chrome-only boxes. Matched inline boxes, including `display:inline-block`
links, still go through geometry comparison.

Brokkr writes scored mismatches to `offenders.txt` in the fixture's run
directory. Missing boxes come first, then geometry mismatches by largest
absolute delta. Ties sort by path. Geometry deltas are pipeline minus reference. The highest-ranked
offenders, up to
`[litehtml] offender_print_limit` (default 10), print below the fixture's row
when its status is `FAIL_THRESHOLD` or `REGRESSION`.

Only a generation with scored mismatches gets a list. A `PASS` can list
mismatches within the fixture's overall score thresholds.

## Statuses

A fixture or snapshot ends in one of `PASS`, `NO_BASELINE`,
`FAIL_THRESHOLD`, `REGRESSION`, `EXPECTED_FAIL` or `ERROR`. Sluggrs reaches
all but `EXPECTED_FAIL`, since `[[sluggrs.snapshot]]` has no
expected-outcome field.

A litehtml `expected = "fail"` fixture that passes is reported as `PASS
(unexpected pass: ...)` and counted separately in the summary. It doesn't
fail the run, since the render improved, but the stale expectation is named
so you drop it.

Sluggrs retries a missing `approved.png` once when the local store expects a
baseline. If it is still absent, sluggrs reports `ERROR`. If the first PNG
disappears before brokkr records its publication, it can still show as
missing a baseline.

For scored comparisons, brokkr checks absolute thresholds before the
approval ratchet. A score
outside a threshold is `FAIL_THRESHOLD`, or `EXPECTED_FAIL` for a fixture
marked `expected = "fail"`. If the score clears the thresholds, the ratchet
reports `REGRESSION` when pixel difference rises or element match drops by
more than `regression_tolerance` (default 0.5 percentage points).

Brokkr warns when a score threshold in the config is `nan`, `inf` or
`-inf`. It loads and compares with the configured value.

`visual-status` adds `(improved)` to a pass when at least one metric
improves beyond that tolerance and every comparable metric stays within the
allowed worsening. The delta column shows the change in pixel difference.

`NO_BASELINE` means sluggrs rendered the snapshot and found no approval.
It counts as awaiting approval and leaves the exit code unchanged. To set a
baseline, run `brokkr approve SNAPSHOT_ID` or `brokkr approve --all` after a
clean run.

brokkr records a snapshot whose binary exits 0 but omits the
`{"adapter":...}` stdout line as one `ERROR` row; it doesn't abort the
remaining snapshots.

## prepare

`prepare INPUT.html OUTPUT.html` normalizes raw email HTML into a
self-contained litehtml fixture. Relative HTML paths start in the working
directory after any `-C` options. The font and image cache stay relative to
the directory containing `brokkr.toml`.

`prepare` performs these steps:

- replaces images with correctly-sized gray PNGs
- removes external stylesheet links and external `@import` rules
- removes external background images from CSS and legacy `background` attributes
- injects the Ahem font
- pretty-prints

`prepare` shells out to a Node.js script. Its image cache is in
`.brokkr/prepare-cache/`. Brokkr caches responses by URL hash after reading
their image dimensions. Downloads, cache hits and base64 image data URIs
have a 20 MiB per-image limit. Brokkr checks the PNG pixel data and uses
image headers for other formats. It clears interrupted cache writes at
startup, discards invalid entries on lookup and prunes older entries as
needed. A hit is a regular file with one link, read without following a
symlink; any other entry is a miss and is never read or touched through.
A fresh response replaces that name by rename, and a failure to store it
costs only the cache entry. Pruning counts and removes regular entries
only. A later run retries failed fetches. Fetches send a browser-like
User-Agent.

Each placeholder has at most 4,194,304 pixels and 16,384 pixels per edge.
When image data cannot supply a usable size, brokkr uses the image
attributes and styles to size the placeholder. If those dimensions also
exceed the limits or are unusable, it uses 200x100 for images and 100x100
for inline SVGs.

The prepared fixture should lay out like the raw email, so `prepare` follows
these fidelity rules:

- It drops `srcset` even when an image lacks `src` or uses a relative path.
  It replaces a whole `background-image` value if any layer uses an external
  URL. It keeps data URLs when all layers use local data or gradients.
- In the `background` shorthand, it replaces each image function that uses
  an external URL with `none`. It keeps other layers and settings, including
  the background color.
- It never overwrites author `width` and `height` attributes. The fetched
  natural size fills in only when the author provided neither, since the
  placeholder PNG itself has the natural size.
- It re-encodes pre-existing image data URIs (JPEG, GIF, PNG) to gray
  placeholders too, idempotently.
- It rewrites every author `font-family` declaration to `'ahem'`, keeping
  `!important`, and removes author `@font-face` rules, rather than fighting
  the cascade with a zero-specificity universal rule.
- In a stylesheet or `style` attribute that doesn't parse, such as one
  wrapped in `<!-- -->`, it matches `font-family`, `url()` backgrounds and
  the `background-color` of a bare `img` rule by pattern instead, and says so
  on stderr. In that case it handles `background` shorthand by layer but
  only matches a leading `url()` in `background-image`.
- The pretty-printer keeps runs of inline siblings and comments verbatim
  on one line regardless of length. It also preserves script and style text
  after CSS rewriting.

The manual `scripts/litehtml-prepare/smoke.js` helper exercises these rules
offline (`node scripts/litehtml-prepare/smoke.js`) once that package's
dependencies are installed, including the rejection of unknown options for
all three subcommands. It isn't part of `brokkr test` or `brokkr check`.

`prepare` and `html-extract` stage regular-file output beside its
destination and rename it into place after a complete write. An
interruption can leave the staging file and preserves the previous HTML
until the rename. A destination symlink stays in place and brokkr publishes
to its target, including targets with non-UTF-8 names. Other hard links to
the previous file keep the previous bytes. Streams such as pipes and devices
use a direct write.

`prepare`, `html-extract` and `outline` check the HTML input path before
setting up the script cache. `prepare` also checks the Ahem font path before
setting up either cache.

## html-extract

`html-extract INPUT.html [--selector S | --from S --to S] OUTPUT.html`
extracts a sub-fixture from prepared HTML: `--selector` for a single
element, `--from` and `--to` for a sibling range. It keeps ancestor
attributes, including those on `<body>`. Relative input and output paths
start in the working directory after any `-C` options.

Extraction keeps `<colgroup>` definitions and empties unselected sibling
cells in place. It preserves the contents of retained script and style
elements. Content in omitted rows can still affect auto-layout column widths
in the full email.

## outline

`outline INPUT.html [--depth N] [--full] [--selectors]` prints a structural
overview of prepared HTML: sections, image dimensions, text previews and
suggested CSS selectors for `html-extract`. Relative input paths start in the
working directory after any `-C` options.

`--depth` limits ordinary rows.
Deeper sections still appear, with their selectors when you pass
`--selectors`. The outline goes to stdout and operator messages go to stderr.
The command fails if writing or flushing the outline fails.

Brokkr skips subtrees with inline `display: none` or a zero `max-height`
and `overflow: hidden`. Fractional heights such as `0.9em` stay visible.
