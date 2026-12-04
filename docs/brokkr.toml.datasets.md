# brokkr.toml datasets

This page covers host dataset config: the entries a dataset holds, what
brokkr validates at load, and who reads them. Dataset structure is the
per-key reference.

Two kinds of project use host datasets:

- the map-data projects, which use the PBF, OSC, PMTiles and polygon entries
  described below
- projects that pin out-of-git inputs with `path` plus `xxh128`

Other project-specific inputs belong in their project's config. Datasets are
host-scoped: they live under `[HOSTNAME.datasets.NAME]`, never in a global
`[datasets]` table. `brokkr man config` has the host example.

You can keep host dataset blocks in a file shared between projects and pull
them in with `include` (`brokkr man config include`). Registration edits the
file that defines the dataset, not necessarily `brokkr.toml`. The `data` and
plain dataset `path` values resolve against each including project's root.
Relative `file` paths resolve against the host's `data` directory. brokkr
keeps spaces in filenames and accepts absolute paths and parent components
(`..`), including paths that reach outside `data`.

## Dataset structure

A dataset table holds file entries grouped by kind, plus a few top-level
fields:

- **`pbf.VARIANT`**: PBF file entries keyed by variant name (`raw`,
  `indexed`, `locations`, for example). Each has `file`, an optional
  `xxhash` (XXH128) and an optional `seq`. Two optional booleans assert
  properties of the file itself, both default `false`: `locations_on_ways`
  (node coordinates are embedded in ways) and `force_sorted` (nodes are
  monotonic, so the compact node store is safe). brokkr reads neither;
  elivagar's own tools and script benches read them from the composed
  config.
- **`pbf.VARIANT.expect`**: accepted for compatibility and unused. The keys
  `check-refs`, `check-refs-relations`, `check-ids`, `check-index`,
  `check-locations` and `check-locations-agreement` accept `"clean"` or
  `"violations"`. `diff` maps OSC sequence keys to `"same"` or `"differs"`.
  Unknown keys and invalid values still fail config load. Include
  composition still preserves expectations when only `file` is overridden.
- **`expect.diff-snapshots`**: accepted for compatibility and unused. Keys
  are `"XXHASH+XXHASH"`, in either order and hex case; values are `"same"`
  or `"differs"`. Invalid digests and duplicate unordered pairs still fail
  load.
- **`osc.SEQ`**: OSC diff file entries keyed by sequence, with `file` and an
  optional `xxhash` (XXH128). Use decimal sequence numbers for consumers
  that require them. brokkr keeps the key as written, so `4705` and
  `04705` select different entries and existing nonnumeric keys still load.
- **`snapshot.KEY`**: another point-in-time capture of the dataset. It has
  its own `pbf.VARIANT` and `osc.SEQ` tables, shaped like the top-level ones
  and resolved under the same data directory. The top-level tables are the
  `base` snapshot.
- **`pmtiles.VARIANT`**: PMTiles archive entries keyed by variant name
  (`elivagar`, for example). Each has `file` and an optional `xxhash`
  (XXH128). brokkr validates them at load and `brokkr env` lists them, but
  no built-in command opens one. A project's own tools read them from the
  composed config (nidhogg's server wrapper does), and a script bench sees
  them in the resolved view.
- **`polygon.NAME`** (pbfhogg, optional): GeoJSON extract regions keyed by a
  name matching `[a-zA-Z0-9_-]+`. They're dataset-level like `bbox`, shared
  by every variant and snapshot. Each has `file` and an optional `xxhash`
  (XXH128). `brokkr env` and script benches can use them.
- **`origin`, `download_date`, `bbox`**: top-level dataset fields. brokkr
  parses `bbox` at config load as four finite `lon_min,lat_min,lon_max,
  lat_max` coordinates. Longitude must be within -180..180, latitude within
  -90..90, and each minimum must not exceed its maximum.
- **`data_dir`**: a top-level dataset field that loads but that no built-in
  command reads. It's present in a script bench's resolved view.
- **`getid_ids`, `getparents_ids`**: ID lists that brokkr validates at load
  and no built-in command reads. A script bench sees them as configured in
  the resolved view, and pbfhogg's getid and getparents benches take their
  IDs from them. Each entry is `n`, `w` or `r` followed by a decimal ID
  from 0 to 9223372036854775807. Lists must stay non-empty and free of
  duplicates after parsing (`n1` and `n01` collide). brokkr keeps the
  parsed order.

  Neither list is part of a script run's pairing key, so changing one leaves
  the key unchanged when the other pairing inputs stay the same. A change
  between two runs' stored configs can appear under `config differs`, but
  runs on different hosts can read different lists from one stored config
  with no path named. A script that records the IDs it used shows the
  change in its record. Stored typed rows keep the `ids=` qualifier where
  the configured list differed from the built-in one (`brokkr man
  results`).

brokkr parses every digest value as 32 hexadecimal XXH128 digits, in either
case, and rejects other digest formats at config load. For a retired
`sha256` field, use `xxhash` alongside `file` or `xxh128` alongside `path`.
If you have a SHA-256 digest, delete the field and copy the XXH128 digest
from `brokkr env --hash`. Dataset, variant and snapshot names can be `sha256`.
A dataset with `xxh128` and no `path` still loads for compatibility.
That pin has no input to verify.

`brokkr env` lists every `pbf`, `osc`, `pmtiles` and `polygon` entry, and
every `snapshot.KEY.pbf.VARIANT` and `snapshot.KEY.osc.SEQ` entry. It names
entries by kind, such as `DATASET/pbf.VARIANT`, `DATASET/polygon.NAME` and
`DATASET/snapshot.KEY.pbf.VARIANT`. It quotes names that contain separators
such as `.` or `/`. A plain `path` appears under the dataset name alone.

Each input row shows its presence and pin status. A `file` must point to
a regular file. A plain `path` may also point to a directory. If an input
has no pin, `brokkr env` prints its digest (`no hash configured,
actual: ...`). A dataset with no inputs shows `(no files configured)`.
Inspection errors are reported separately from missing inputs.

Plain `brokkr env` reads no dataset contents. It checks pins against cached
digests, and an input without one shows `(present, not hashed)`.
`brokkr env --hash` reads those inputs in full, which can take minutes for
large datasets, and caches each digest. Interrupting it keeps the digests
it finished. The cache covers settled files on supported local filesystems
and lasts until the next boot.

A report shares file digests across aliases with matching file stamps and
tree digests for repeat paths using the same codec. All rows share a limit
of 250,000 tree entries, and a row says when the limit prevents a digest.

This example declares one dataset with a PBF variant, an OSC diff and a
polygon:

```toml
[plantasjen.datasets.denmark]
origin = "Geofabrik"
download_date = "2026-02-20"
bbox = "12.4,55.6,12.7,55.8"
getid_ids = ["n115722", "w2080", "r174"]    # read by script benches

[plantasjen.datasets.denmark.pbf.indexed]
file = "denmark-with-indexdata.osm.pbf"
xxhash = "1234567890abcdef1234567890abcdef"
seq = 4704

[plantasjen.datasets.denmark.pbf.indexed.expect]   # compatibility, unused
check-refs = "clean"
check-ids = "clean"
diff = { "4705" = "differs" }

[plantasjen.datasets.denmark.osc.4705]
file = "denmark-4705.osc.gz"

[plantasjen.datasets.denmark.polygon.copenhagen]
file = "polygons/copenhagen.geojson"
```

## Directory pins

Set `tree_digest = "v1"` on a dataset with a directory `path` to cover native
relative path bytes, all subdirectories, and regular file contents. An
empty directory can have a v1 pin. The configured path may resolve through
symlinks and mounts. Inside the tree, brokkr refuses symlinks, special
files, and mount crossings, including bind mounts. A v1 walk requires
Linux `openat2` and procfs.

The default `tree_digest = "legacy"` keeps existing pins verifiable. It
maps invalid UTF-8 bytes in relative names to replacement characters,
omits directory entries, crosses mounts, and hashes symlink target text
without following the link. It refuses a tree with no files or links.
Both formats ignore permissions, ownership, timestamps, and hard-link
relationships. Keep the tree stable while brokkr hashes it.

To create a v1 pin or migrate an existing directory pin, set
`tree_digest = "v1"`, run `brokkr env --hash`, and copy the reported digest into
`xxh128`. The value is still 32 hexadecimal digits. The selector only
applies to directories. Regular files keep their content digest.

## Variant selection

No built-in command selects a dataset entry. Script benches declare and bind
their own params, and read the entries from the resolved view (`brokkr man
bench-config`).
