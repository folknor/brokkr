# sluggrs project

This page covers the sluggrs project, selected by `project = "sluggrs"` in
`brokkr.toml`. sluggrs shares the visual commands with litehtml, but renders
snapshots with its own pipeline binary and compares them with approved PNGs.
The sections below cover the `[sluggrs]` config, snapshot outputs and the
snapshot store. The shared command surface and status meanings are in
`brokkr man visual`.

## Config

The `[sluggrs]` table sets the render size and comparison settings, and each
`[[sluggrs.snapshot]]` entry declares one snapshot. This example shows every
key:

```toml
[sluggrs]
width = 800
height = 600
pixel_diff_threshold = 0.5
regression_tolerance = 0.5   # optional, ratchet slack in pp
pixel_fuzz_percent = 5       # optional, per-channel match tolerance

[[sluggrs.snapshot]]
id = "home"
description = "home page"
fonts = ["assets/fonts/body.ttf"]
optional_fonts = ["assets/fonts/emoji.ttf"]
```

`[sluggrs]` requires `width`, `height` and `pixel_diff_threshold`. The
threshold is a pixel-difference percentage, in percentage points. Two keys
are optional, default to the values shown, and mean what they do for
litehtml (see `brokkr man visual`):

- **`regression_tolerance`**: finite, at least zero
- **`pixel_fuzz_percent`**: an integer from 0 to 100

Each `[[sluggrs.snapshot]]` requires a unique, path-safe `id`, a
`description` and a `fonts` list. brokkr resolves font paths under the
project config root and passes them to the snapshot binary as `--font`
arguments. `optional_fonts` is an optional list of paths passed as
`--optional-font`; omit it or leave it empty when you need no optional fonts.
brokkr rejects duplicate IDs, and IDs that could escape the `snapshots/ID`
artifact directory, before a visual command runs.

## Snapshot outputs

Brokkr writes rendered output to `.brokkr/sluggrs-runs/RUN/ID/output.png`,
where the snapshot binary also writes its receipt, `output.png.receipt.json`,
and compares it with `snapshots/ID/approved.png`. Approval checks the bytes
and render inputs from the latest completed result against that receipt. See
`brokkr man visual approve` for when to rerun `visual` before approving.

New approvals store the rendered pixels and their approval record in
`approved.png`. Commit that image to share the baseline. Existing approved
images can still use their stored approval records. `visual` and
`visual-status` report an error for an invalid or unmatched baseline.
When `visual` reads a valid embedded approval, it remembers publication in
the local store. See `brokkr man visual statuses` for how a missing image
affects the result.

Brokkr exempts the approved PNG and its staging file under your sluggrs
project directory from the measurement cleanliness check. You can approve
more images before committing an earlier approval, or retry an interrupted
approval that left a staging file.

## Snapshot store

brokkr keeps sluggrs snapshot runs, results and local approval history in
`.brokkr/sluggrs-visual.db`. See the
[visual command reference](../commands/visual.md) for how legacy rows
are read. `brokkr clean` keeps the store.
