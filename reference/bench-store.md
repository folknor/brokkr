# The bench store

This page covers how brokkr stores script-bench runs, and the contract a
writer, a reader and a results server share. The code is the
`brokkr-bench-store` crate (`crates/bench-store/`). brokkr's side of it is `src/bench/evidence.rs`: where
the file lives, turning a sidecar capture into evidence, and credential
redaction. The history of the retired typed measurement commands is here
too, as `legacy-` benches (`docs/commands/results.md`, "Legacy history");
brokkr no longer reads the per-project `.brokkr/results.db` and
`.brokkr/sidecar.db` files they wrote. The run document, Derived,
not submitted, Publication, Marks and Reading define the store itself; On
the wire defines the results server protocol and brokkr's client; The
migration chain defines the schema.

## Where it lives

The store is one SQLite file per user, `$XDG_DATA_HOME/brokkr/bench.db`
(`user_dirs::bench_db`), shared by every project. Each run records its
project, and its checkout as data, since clones of one project share its
history. The file's housekeeping:

- `brokkr env` lists it, and names a configured results server.
- `brokkr check`'s free-space probe covers it.
- `brokkr clean` never removes it, and nothing prunes it.

Keep the file on a local filesystem. Every writable open, including a
migration, requests WAL (write-ahead logging) and fails if SQLite returns
another journal mode. Read-only queries on the current schema accept the
existing journal mode. SQLite on a network mount isn't supported.
A results server owns its file locally, and you reach it over the network
instead.

When the user-wide config names a server (`results_server`,
`docs/brokkr.toml.md`), brokkr uses it in place of this file for every
project. `brokkr bench` publishes there, `brokkr results` reads there, and
brokkr neither reads nor writes the local file. The two are one store behind
two backends, never merged: runs already in the local file stay there.

If the user-wide TOML fails to decode, brokkr names the file and includes the
line number when the decoder supplies a location. It omits the decoder's
message and source excerpt, which can quote credentials.

## The seam

The store crate's direct dependencies are these:

- rusqlite, serde, serde_json, toml (a recorded `--config` rustflags
  placement is a TOML list) and xxhash-rust
- `brokkr-policy`, whose `declare!` the store calls to declare its defaults
  for enforcement and `brokkr env --policies`
- `brokkr-sqlite`, the connection policy, ownership stamps and transactions
  every brokkr SQLite store shares, and the literal search predicates its
  listing builds
- `brokkr-cargo-flags`, Cargo's decoding of a flags value, which
  `src/rustflags.rs` also uses, so a build's composition and the store's
  judgment of it read one rule

The `bench-store-is-a-leaf` dependency rule in brokkr's `brokkr.toml` holds
the crate to that list, for every dependency kind. It judges direct edges by
package name: no HTTP stack and no brokkr package beyond the three shared
crates. It doesn't see features, versions or what an allowed crate itself
depends on. Each catalogue is `pub`, so the CLI's index reaches it. The
`brokkr` binary and the results server both depend on the crate and get the
same document, validation, migration chain and transaction. A results
server is the store with a network layer in front, never a second schema.

The caller resolves the path and creates its directory. Open and migration
errors keep that spelling without using brokkr's project-aware renderer.
The caller also redacts credentials before a document leaves the process
that made it. The crate holds every test of the store itself: the
frozen-step check, the store against its contract (`store_tests.rs`), the
marks (`marks_tests.rs`), the wire's tests (`wire_tests.rs`: the frozen
encoding, strict decoding, `serve` and the failure envelope) and the legacy
schedule decoder's test, which take their store from the shared test scratch
(`brokkr-test-scratch`). Tests that read or edit the schema open the file
through a second connection, since the store exposes no raw one. Only the
adapter's tests stay in the `brokkr` crate (`src/bench/evidence_tests.rs`):
the store's location, the conversion of a capture, an ending and an
environment, and that the store's sample fields are the sidecar's.

The results server is `brokkr-results-server` (`src/bin/results_server/`,
`reference/results-server.md`), which serves the crate's wire contract (On
the wire, below). The client and server share types in `wire.rs`. The
request dispatcher and reply encoder are in `wire/server.rs`.

The server takes its side lock before it opens and migrates its database.
Local opens coordinate through SQLite, including migrations from local
readers. Use a separate file for the server so it owns the schema for the
lifetime of its connection. See Owning the file in
`reference/results-server.md`.

In the `brokkr` binary, the bench runner (`src/bench/runner/`) is the one
publisher of runs and `src/bench/marking.rs` the one writer of marks. Each
writes to the local store or, when the user-wide `results_server` names
one, through `src/bench/remote.rs`. The two share the retry admission and
uncertainty latch in `src/bench/publication.rs`.

## The run document

The unit of a publication and of a whole read is one `RunDocument`: one
attempted run, whole. Attempted means an identity and a persisted outcome
whether or not a result came of it. A build that failed, a run interrupted
before its first iteration and a run whose iterations disagreed are all
stored. An invocation refused by a script's hooks attempted no run, the
builds that failed before `validate_built()` refused it included. The
subsections below describe each part of the document.

### Identity and conditions

A document's identity is:

- a client-generated uuid (32 lowercase hex)
- the project, bench and checkout
- the hostname
- the full commit sha, whether the tree was dirty, and the commit subject
- the start time
- brokkr's version and argv

The start time and the conditions are one observation. A measured run's is
taken as its iterations are about to start, after the builds. A failed
build's is taken as that build starts, and every run stored for that build
has it, however much later it's published.

Its conditions are the kernel, the CPU governor, available memory and the
captured environment, plus two host facts. brokkr records a governor when
every visible CPUFreq policy reports the same one. The host facts are
optional.

- **`previous_command`**: the command with the latest completion time in a
  history snapshot taken just before the run starts. brokkr skips rows
  with a completion time after the run starts and breaks ties by greatest
  row ID. Completion times have one-second precision. Older writers stored
  the time the row was inserted. The stored fields are `{command,
  ended_unix_s, elapsed_ms}`.
- **`fstrim_timer_unix_ms`** records the mtime of the persistent stamp for
  the system `fstrim.timer`. It shows a timer firing. A completed trim
  needs its own evidence.

The `runs` columns are `previous_command` and `fstrim_timer_unix_ms`
(schema step 11).

### The build

A document always records what the build requested: target, profile,
features with host features folded in, and default features. It records
what resolution produced (the bin and cargo's resolved features) and the
artifact digest only as far as the build got. Three more fields follow.

**`lfs_pointers`**, for a `--commit` run, lists the path and oid of each
Git LFS pointer found in the worktree at admission. An empty list means
none were found. Absent means the scan result is unavailable: a live-tree
run, or an older document without the field. The path is the
repository-relative path as text, each invalid UTF-8 sequence replaced, so
two non-UTF-8 paths can share one spelling. It is a label: results compare
prints an escaped preview of the first and a count, and nothing keys,
groups or compares on it. Storing native bytes would be a new
`PROTOCOL_VERSION` (see Strict, one protocol at a time) and buys no
decision, so it is not done; the admission warning previews native bytes
while the checkout is live.

**`lockfile`** records the Cargo workspace's `Cargo.lock` as
`{source, digest}`. For a member, brokkr uses the workspace root Cargo
reports during target discovery. A live member uses the workspace's own
lock. In a commit worktree, brokkr records a workspace lock outside the
member as `tracked` only if the checkout contains it and the commit tracks
it. Otherwise its origin stays `unmanaged` because admission only checks
the member directory for seeding.

- `source` is one of `live`, `tracked`, `seeded`, `retained`, `fresh` or
  `unmanaged`, observed before the build.
- `digest` is its xxh3-128, read from a regular file after a successful
  build. It is absent if the file is missing, is a symlink or another
  non-regular file, or cannot be read. It is also absent for a failed or
  unfinished build or an `unmanaged` layout. For a `tracked` lockfile it can
  differ from the committed file's: Cargo amends one that does not fit the
  manifests, and brokkr puts the committed file back after the build.

The `runs` column is `lockfile` (schema step 10), NULL when not recorded.

**`rustflags`**, for a bench with `rustflags` only, has two parts:

- `additions`: the resolved tokens.
- `placement`: how they reached cargo. That's `"none"` for an empty recipe,
  `{"env": {key, value}}` with the whole value cargo received, or
  `{"config": {args}}`. It's absent when the build stopped before brokkr
  chose one.

Publication refuses:

- a token that is empty or holds a NUL or 0x1f
- `none` beside tokens, or an injection beside none
- an injection that doesn't carry the tokens: an env key other than
  `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS`, or a value not ending with
  them as Cargo decodes it (plain: split on spaces, each piece trimmed, so a
  tab stays inside a token; encoded: every 0x1f field, empty ones
  included); for config, anything but one `--config` entry at `build.rustflags`
  or `target."cfg(all())".rustflags` whose array is exactly them
- an artifact without a placement

The `runs` column is `rustflags` (schema step 13), NULL for every other
run.

### Measurement, params and config

The document records what you asked brokkr to measure: `timing`, `hotpath`
for `brokkr bench --hotpath`, or `alloc` for `brokkr bench --alloc`. A run
stored without the field reads as `timing`. The `runs` table keeps `alloc`
as `measurement = 'hotpath'` with its `alloc` column set. The measurement
column's CHECK can't be widened in place, and rebuilding the table would
cascade through every table that references it.

Params are stored by name. Each has `many`, its resolved `from` path, and
its values in bound order, each a key and, for a file, a digest. `from` is
`None` for a plain string. Otherwise it's the path into the run's resolved
view (`docs/brokkr.toml.bench.md`): `{param}` references substituted,
segments joined by dots, and a segment that isn't a bare TOML key quoted.
An unbound param is absent; a bound empty collection keeps its name and
path.

The store keeps one copy of each configuration snapshot by exact text.
The runner writes sorted TOML prefixed by the comment
`# brokkr-config-v1`. One snapshot codec reads that format, unversioned
TOML and the historical JSON fallback. Comparison and annotation rendering
share the decoded snapshot, including the legacy encoding of annotation
datetimes. The store keeps the original text and digest for replay.

The document also has the iterations requested, the run's outcome
(`completed`, `failed` with a reason, or `interrupted`), and every iteration
that ran, in execution order.

### The schedule

A `brokkr bench --rounds` run has a `schedule`, omitted otherwise. It has
four parts:

- **`invocation`**: the id its invocation's runs share (32 lowercase hex).
- **`plan`**: the same in every run of the invocation. It holds the
  `axis` (`{"param": {"name"}}`, `"build"` or `"bench"`), each
  competitor's and workload's label, `rounds`, and `builds`. `builds` has
  one row per workload of each competitor's build index there, numbered
  from 0 in the order cells first need them: workload by workload,
  competitors in order.
- **`slot`**: `{workload, competitor, round, position}`. The position is
  the competitor's own index in an even round, reversed in an odd one.
- **`phase`**: `"measure"` for a cell, or `{"build": {"build"}}` for a
  build that failed or was interrupted. A build phase is attributed to the
  first slot it serves: round 0, the first cell of that build in that
  order.

Publication refuses:

- a plan of fewer than two competitors, or no workload
- 0 or more than 10 000 rounds, or more than 100 000 slots
- a `builds` row count other than the workloads', or a row length other
  than the competitors'
- builds not numbered as above
- a slot outside the plan, or not at the position its round gives
- a build-phase run that ran an iteration or completed

The document holds the plan whole, so one stored run is enough to name
every slot planned. At rest the store keeps one copy of each plan text in
`plans`, and a run refers to it (schema step 17). A plan has an entry per
workload and an invocation a run per cell, so a copy in each run would grow
with the square of the workload count. Reading a run whole puts the plan
back, and a replay compares against that.

The `runs` columns are `invocation`, `schedule` and `plan`:

- **`invocation`** is indexed, and NULL exactly when `schedule` is (schema
  step 12).
- **`schedule`** holds the invocation, slot and phase as JSON.
- **`plan`** is the row of `plans`. Every scheduled run a publication wrote
  has one, and a summary fails without it.

Keeping one invocation's runs agreed on the plan, each slot held once, is
the writer's job. The store accepts runs that disagree, each with its own
plan. The reader (`brokkr results --invocation`) refuses them. Runs with one
`plan` row have one plan. Two rows can still hold two spellings of one plan,
so a reader that finds two compares the decoded plans.

Protocols before 11 stored `builds` as one index per competitor. A run
stored that way still reads: its list is checked against the competitors
and the slot bound, taken as the row of every workload, and the result is
validated as a published schedule is. The store accepts that shape only
when it decodes a plan it stored: the wire and every new write use the
matrix.

### Iterations and the host trace

An iteration holds:

- its outcome: `completed` with a verdict, where nil and `""` differ;
  `failed` with a reason; or `interrupted`
- its block wall from the call of `bench()`, absent when `bench()` was
  never called
- its `record` as extracted at the end of the sample, a JSON object.
  Absent means extraction never happened, which isn't the same as an
  extracted empty table.
- its children in launch order
- its **host trace** (`host`)
- its **managed reset** (`reset`), described below

An iteration of an arm whose `fstrim()` answered true records the reset
it attempted: the procedure (`trim-v1`, `syncfs` then `FITRIM` through the
`brokkr-fstrim` helper), the iteration directory trimmed through, the
device and `f_fsid` the helper reported, each stage as `ok` with its
nanoseconds, `failed` with an errno or `unreported`, the length `FITRIM`
returned, a refusal or the first malformed helper line, how the helper
ended, whether the procedure completed, and boot-clock start and end. The
reset runs after the in-progress cursor is written and before the `start`
reading, so the trace never holds its I/O and the cursor names a reset
that was killed.

The record also keeps whether the helper's output was cut and whether
brokkr could confirm the helper exited; a run that couldn't confirm it
stops the invocation once it's published. Publication refuses an unknown
procedure, a reset ending before it starts, a reset marked completed whose
stages, target, length, ending or capture don't show it, a completed
iteration over a reset that didn't complete, and a completed run whose
iterations don't all record one or all omit it. The `iterations`
column `reset` holds it as JSON (schema step 15); absent means no managed
reset was recorded, which is every earlier iteration.

The host trace is absent, and omitted, for an iteration never admitted and
for every iteration stored without the field. Every time in it is
`CLOCK_BOOTTIME` in microseconds, read straight after the observation it
stamps. Readings with the same boot and clock offset order and subtract
across iterations, runs and projects. The trace holds:

- the boot id
- the block device sampled for the iteration container, absent with no
  single block device, as on btrfs
- `previous`: the cell cursor as the iteration found it (The cell cursor,
  below), and whether the iteration's own in-progress cursor was written
- `block_start_us`: when `bench()` was called, read on the boot clock as it
  was; absent when it never was, or when that read failed. A child's
  `origin_offset_us` counts from the same moment on the monotonic clock, so
  the sum places a child on the trace only while the host stays awake; a
  child's boot launch reading (Children, Boot interval) places it exactly.
- a boundary or periodic reading whose boot clock read failed is absent,
  never stamped zero
- the `start` reading before `bench()`, and the `end` reading after it
  returned
- the `released` reading after the iteration directory's release, with
  whether that release completed. When it didn't, brokkr left the
  directory to a later scan, and cleanup I/O may follow.
- the periodic readings between, every 100 ms from a thread of their own,
  independent of any child. If the thread fails, the trace keeps its
  boundary readings and the run log records the sampling failure.
- `capped` when the run's 100 000 periodic readings ran out. brokkr keeps
  the boundary readings and cursor past the cap, a few hundred bytes per
  iteration.

The device is `{name, major, minor, layer, diskseq}`. `layer` is `disk` for
a whole disk, or for a partition promoted to its disk so its counters
include sibling partitions. It's `mapped` for a dm, md or loop node, whose
counters are its own. A reading keeps a device's counters only while the
device's sysfs name still holds the numbers and `diskseq` resolved.

A reading is `{at_us, dirty_kb, writeback_kb, device}`. The memory parts are
`/proc/meminfo`'s `Dirty` and `Writeback`. The device part is its cumulative
`stat` counters `{sectors_written, writes_completed, write_ticks_ms,
in_flight, sectors_discarded}`, discards absent on a kernel without them.
Each part is absent when its read failed, never zero.

Publication refuses:

- a negative reading, or readings out of order
- counters with no device, the trace's or the predecessor's
- a negative block start
- a predecessor of the same boot whose end is stamped after this start

The writer checks its own trace against those rules first. It drops a
predecessor that would be refused, and doesn't store a trace still refused,
so no cursor file costs a run its publication.

The `iterations` column `host` holds the trace without its periodic
readings. Those are `host_readings` rows by ordinal (schema step 11).

### The cell cursor

The **cell cursor** is a per-user file beside the global lock
(`bench-cell.json` in brokkr's state directory), and only a holder of the
lock writes it. An iteration reads it and replaces it with `in_progress`
naming itself (`{run, project, bench, iteration, boot_id}`). After its
release, the iteration replaces it with `ended`, carrying its device and
`released` reading. When that reading's boot clock read failed, there is
no stamp to end on, so the `in_progress` entry stays and brokkr warns.

`previous` can name the last cell in any project or publication destination,
including a cell whose run was never published. `in_progress` means that
cell never recorded its end, so the gap and what happened in it are unknown.
The local cursor also carries the writer's boot clock offset. The writer
omits a same-boot ending when the offsets differ or either offset is
unavailable. This includes a legacy cursor with no offset. A kernel built
without time namespaces has no `timens_offsets` entry; its offset reads as
zero, since nothing can shift its boot clock. Stored run
documents carry the predecessor admitted when the run was written.

A failed in-progress write is recorded as `cursor_written` false, and
brokkr removes the older entry, so a later cell finds none rather than
taking it as its predecessor. Only when the removal fails too can a later
cell read the older entry across this one unseen. Replacement is a rename,
so the guarantee covers process death, not power loss.

A reader shows the gap: elapsed time and device deltas from the
predecessor's `released` reading to this `start`. With no `start` reading,
it still names the predecessor and calls the gap unknown. It's derived,
never stored, under three rules:

- elapsed time only within one boot, with matching offsets checked by the
  live writer
- device deltas only when both sides name one device with one `diskseq`
- no deltas across a counter regression

### Children

A child holds:

- its program, argv and environment additions, and pid
- its origin, offset from the start of its iteration's block on the
  monotonic clock, and its wall: its lifetime, up to its observed exit
- its ending: exited, signal, stop marker, deadline (a whole `Duration` in
  seconds and nanoseconds), interrupted, or wait failed. The ending is
  evidence only, since the script decides what an exit means. A stop marker
  ending also has its stop (Stop, below).
- its evidence: the `/proc` samples, every FIFO record in one arrival order
  (markers, counters, sealing emissions and terminal records, with their
  call stream), the capture loss by cause, the clock check, and the
  call-id census. The evidence also holds `cpu_tick_hz` when the capture
  host's procfs CPU tick rate is known.

Stamps stay on the child's own clock and are never rebased; an off-contract
stamp is kept as it came. Library call boundaries aren't stored: only a
library call document supplies them, and a script bench parses none.
Schema step 16 adds a nullable positive tick rate to `children`. An absent
rate stays absent on read and republication. Protocol 14 includes the field
when present.

The bench runner spends a run-wide sidecar budget across these children.
`SidecarCounts` counts each retained sample, record and census entry.
`RunDocument::validate_sidecar_budget` checks that budget before the runner
sends a new document to either backend. General format 1 validation also
accepts evidence collected under per-child budgets, including exact retries
of documents already published.

The fields below are each omitted when absent, so a child without one
encodes as a child stored before the field existed.

### Delivery

The evidence's `delivery` holds what the child's marker FIFO delivered beside
what its producers reported (`reference/measure-harness.md`, Producer
reports). It has:

- `framed`: the newline-terminated lines brokkr read over the whole capture
- `report`, one of `unattached` (no producer attached), `unknown` with a
  `reason` (`not_offered`, `release_failed` or `contradictory`), or `counted`

A `counted` report has `declarations`, `attempted`, `whole`, `failed` and the
completed clock declarations in `clocks`, `PRODUCER_CLOCKS_MAX` at most. Each
clock says what it `advances` on, `boot` or `monotonic`, and has a
`calibration` when one was made: `stamp_us` between `boot_from_us` and
`boot_to_us`. More declarations than clocks says that some were past the
limit or never completed.

The fields are observations. Losses, lines nobody reported and misplaced
stamps are derived when shown, and no verdict is stored. Publication and read
both refuse more outcomes than attempts, more clocks than declarations or
than the limit, and a calibration that ends before it begins. The clocks are
bounded per child and take nothing from the run's sidecar budget. The
`children` column is `delivery` (schema step 19), a JSON object, NULL for a
child stored before the field existed, which is absent on read and
republication.

### Stop

A stop marker ending holds a `StopWall`: the child's measurement up to the
marker, beside its lifetime. It has:

- `procedure`, `stop-marker-v1`: the wall ends as brokkr recognizes the
  marker, woken by the write, or at the child's exit when brokkr observed that
  first
- `wall_us`, from the child's launch on the monotonic clock
- `boot_us`, the same end on the boot clock, absent when that clock couldn't
  be read there

A child stored without a stop was stopped by a brokkr that looked for the
marker on its 100 ms ticks and at the exit, and kept only the lifetime. Its
true wall to the marker isn't known: the excess can include a wait for the
tick, the drain and the kill or grace. So stored walls are never corrected, and the pairing key
keeps the two kinds apart instead (Derived, not submitted).

Publication refuses an unknown procedure, a negative span, a stop after the
child's end on either clock, a `boot_us` without a boot launch, and a run whose
stop marker endings don't all agree on the procedure or its absence. Schema
step 18 keeps the stop as the `children` columns `stop_procedure`,
`stop_wall_us` and `stop_boot_us`, all NULL for every other child. Protocol 19
added it to the ending.

### Capture

A child of a call marked `hotpath` also holds its **capture**: the stage
name, its occurrence, and the outcome. The occurrence counts the stage's
marked calls so far in the iteration, from 1, whatever became of each, so
within an iteration a stage's occurrences run 1..n in launch order. The
outcome is one of:

- `captured` with the report, a JSON object nested at most 64 levels deep
- `missing` for an empty report
- `invalid` or `unreadable`, with a reason
- `over_budget` when the raw or serialized report exceeds the capture budget

The supervisor's ending and the lease release decide whether a call returns
to Lua. A measured call records its child and capture first. The real and
fixture hosts apply the same decision and capture rules. One strict JSON
parse produces both the stored report and the Lua values. The Lua projection
represents wide integer tokens as decimal strings.

An unmarked child has none. A `completed` run measured `hotpath` or `alloc`
holds a capture in every iteration, and every capture it holds is
`captured`. Any other run may hold any outcome.

### Executable

A child of a `program` call, which ran an external program in place of the
built snapshot, also holds its **executable**: the absolute path brokkr
resolved and launched. With it is either that file's xxh3-128 digest as
read at launch, or why brokkr couldn't read it. It's evidence of what was
there, not a pin: brokkr doesn't see a file replaced between the digest and
the exec.

Absent means no separate observation: the snapshot child, whose identity is
the build's artifact, and every child stored before the field existed. It
isn't part of the pairing key. `brokkr results --compare` names the
executables whose observed identities differ.

### Stderr

A child whose stderr brokkr spooled also holds its **stderr**:

- whether its call's borrow was released before the snapshot. Without the
  release, something the child started may still have been writing, so
  what follows is what the spool held then.
- the spool's size as observed, absent when brokkr couldn't observe it
- its tail

The tail is one of:

- `kept`, with the count of raw bytes kept (the last 64 KiB at most) and
  their text, each invalid UTF-8 sequence replaced. `cut` is set when
  earlier bytes weren't kept, so the text may open mid-line.
- `over_budget`, when the run's 16 MiB of raw tail bytes had run out. An
  empty stderr is always kept.
- `unreadable`, with its reason

It's evidence of how a child's stderr ended, never its whole log. Absent
means not observed: every child stored before the field existed.
Publication refuses:

- a kept tail without a size
- a raw count past 64 KiB or past the size
- a `cut` that isn't exactly "fewer raw bytes than the size"
- a text shorter than its raw count, or over three times it (the most
  replacement expands to)
- a run whose kept raw bytes pass 16 MiB

### Measured

A child of a call marked `measured` also holds the **measured** flag: its
wall is its iteration's result (Derived, not submitted). An iteration holds
at most one. A `completed` run's iterations either all hold one or none
does; a `failed` or `interrupted` run may stop before a later iteration
reached its marked call. The flag is omitted when unset, so every unmarked
child encodes as one stored before the flag. The `children` table keeps it
as a `measured` column (schema step 7), defaulting to unset.

### Cache

A child of a call that prepared inputs `cold` or `warm`
(`docs/commands/bench.md`, Page cache) also holds its **cache** account:

- the `procedure` it followed, `page-cache-v1`, so a later procedure's
  counts are never read as this one's
- the scan's start and end, from the block's start
- per prepared inode, in the order the call listed them: every path listed
  for it, its mode, its size, and the bytes the scan found resident

The counts accumulate over the scan interval; they aren't one snapshot.
Absent means brokkr recorded no preparation, never a residency: a call that
asked for none, and every child stored before the field existed.

Publication refuses:

- a procedure other than `page-cache-v1` or an empty file list
- a scan that doesn't end by the child's launch
- a path that isn't absolute, or a size past SQLite's range
- a count the mode rules out: `cold` with any byte resident, `warm` with
  fewer than all

Previously accepted nonempty procedure names remain readable and can
replay under the original UUID. The last rule holds because a preparation that didn't establish its mode
fails its iteration and stores no child. Schema step 8 keeps the account as
`child_cache`, `child_cache_file` and `child_cache_path`. It isn't part of
the pairing key; `brokkr results --compare` names it when the sides'
sequences of preparations differ.

### Boot interval

A child also holds its **boot** interval, on `CLOCK_BOOTTIME` in
microseconds, the clock its stamps count on (`docs/commands/measure.md`, The
clock):

- `launch_us`: the reading brokkr took just before the spawn, the child
  clock's zero, absolute like the host trace's readings
- `interval_us`: the span from it to the end observation the wall also
  stamps, absent when the boot clock could not be read there

The interval differs from the wall by any suspend, and by the skew of
reading two clocks in turn. A reader places the child on the host trace at
`launch_us`, and closes its timeline at `interval_us`, or at the wall when
that is absent. A child stored before the field existed has neither, and a
reader falls back to the wall and to the block start plus the origin offset,
which a suspend misplaces. The sidecar reader also warns and uses the wall
if it encounters a negative stored interval.

Publication refuses a negative reading or span. Schema step 14 keeps them as
the `children` columns `boot_launch_us` and `boot_interval_us`; the reader
refuses a span without a launch. Neither is part of the pairing key.

### Format and strictness

Every struct refuses unknown fields, so the store refuses a document a newer
writer extended rather than storing it short of its new fields. That
refusal, not `format`, keeps an older store from taking a newer document.

The document also has `format`, which moves only when what a document
already says would read differently. An optional field added and omitted
when absent (a child's `executable`) leaves `format` alone, since every
document without it means what it always did. The outcome and ending enums
are externally tagged for the same reason: an internally tagged unit
variant would drop any field beside its tag.

The SQL codecs pair the typed read and write projections against the frozen
schema. Both ending paths require a deadline's nanoseconds to be below one
second. The resolved build decoder requires both of its columns or neither.

Publication also refuses what wouldn't read back as it came:

- a record or a captured report nesting deeper than 64 levels; the
  reader's JSON parser stops at 128
- captured reports above 16 MiB each or 128 MiB in total, measured as
  compact JSON
- a capture count past SQLite's signed 64-bit range

## Derived, not submitted

The store computes what follows from the document, so every writer agrees
and a replayed document compares equal to the stored one. It derives:

- **The result.** A run has one exactly when its outcome is `completed`.
  The result is the first iteration with the smallest result wall: its
  measured child's wall when it marked one, else its block wall. A measured
  child with a stop counts the stop's wall, any other its lifetime.
  Publication refuses a `completed` run unless it holds every requested
  iteration, each completed with a wall and an extracted record, all with
  one verdict, and a built artifact. A `failed` run may hold only completed
  iterations (a verdict disagreement, or a failure after the last one). A
  `failed` or `interrupted` run may hold none. Iterations of a run without
  a result are evidence only, and never pair or compare.
- **Positions.** A sample's index is its position. A record's arrival index
  is its position across every kind. A marker's index is its position among
  markers.
- **The pairing key**, described below.
- **The config digest**: xxh3-128 of the text, as 32 hex digits. A digest
  already naming a different text is refused, not shared.

The pairing key is the project, the bench, and each bound param by name
with its `many` flag and its values' keys and digests in bound order. It's
tagged by what the run measured:

- A run measured `timing` none of whose children, in any iteration,
  captured a report is keyed `bench-pair-v1`. That's the key every run had
  before captures existed, so that history keeps pairing.
- A run measured `hotpath` is keyed `bench-pair-v2` with the class
  `hotpath`, and one measured `alloc` with the class `alloc`.
- A `timing` run that captured anyway, its build instrumented by other
  means, is keyed `bench-pair-v2` with `incidental`. No two classes ever
  pair.
- A run any of whose iterations marked a measured child is keyed
  `bench-pair-v3` with its class and `measured-child`, so a run ranked on a
  child's wall never pairs with one ranked on the block's.
- A run whose iterations recorded a managed reset is keyed `bench-pair-v4`
  with the reset's procedure (`trim-v1`) around the key the rules above
  give it, so a trimmed run pairs only with runs trimmed the same way. A
  run that recorded none keeps that key unchanged: no recorded reset is not
  evidence of an untrimmed device, but it never pairs with a trimmed run.
- A run whose result can hold a stopped child's wall is keyed `bench-pair-v5`
  with the stop's procedure around the key all the rules above give it. That's
  a run whose measured child has a stop in any iteration, or any child when
  none is measured. A run of stops without one keeps the inner key, so it
  still pairs with its own history and never with a `bench-pair-v5` run.

The last rule parts such a bench's history at the upgrade on purpose. The
older walls can hold a wait for a tick and the child's teardown, and a pair
would show their absence as an improvement no commit made. `without_stop_procedure` gives the inner key, so
a comparison can name the run it would otherwise have paired with.

Collection order, a digest change, whether a param is bound, and the class
all split the key. The commit, the config text, the build, the record and
the brokkr version don't. The key is a projection of the stored params and
children: a later algorithm is a new projection computed from them. Two rows
compare only under one algorithm, never by matching one tag's string against
another's.

The key can't tell a run imported from the typed history from a script
bench's: `legacy-` is a bench name like any other. Every imported run is
keyed `bench-pair-v1`. One pairs with a script run also keyed
`bench-pair-v1` when their resolved names and params agree, so a rename can
continue an imported history in a script bench. A new tag can't part pairs
already stored, since a key is computed at insertion. On future script runs
it would also part them from the script history keyed `bench-pair-v1`. A
comparison instead names a version difference under the pair. It recognizes
an imported run by its brokkr version, and points only at older pairs that
agree on being imported or not.

## Publication

`Store::publish`, under one `BEGIN IMMEDIATE`, looks up the document's
uuid; a new one is validated and then either every row is inserted or none.
The uuid is the request id:

- A uuid already stored is answered `AlreadyStored` when the stored
  document equals the submitted one, unvalidated, so an exact replay
  keeps its answer when a publication-only check later tightens. A check
  the read itself applies still decides a replay.
- It's refused as a conflict when the documents differ, valid or not.
- A stored run that can't be read back is a store failure, never a
  conflict.

The answer to a replay is reconstructible from the run itself, so no
separate request record exists for this write kind. A write kind that
deletes runs would need one, since a deleted run can no longer answer its
publication's replay.

Errors say what a writer may conclude:

- **`Refused`** (the request, the store's version or the file),
  **`Conflict`** and **`Failed`** (anything before the commit): known
  unapplied.
- **`CommitUncertain`** (the commit itself errored): may have been
  applied. Republishing the same document settles it.

## Marks

What you say about stored runs afterwards lives beside them, never in them
and never in `brokkr.toml`. A stored run is never edited or deleted, and a
bench retired here stays hidden after its table is gone from the config.
The code is `marks.rs`.

**The log.** `Store::mark` appends one `MarkRequest` to the `marks` table,
the exact request as submitted: a client uuid, the project, when and on
which host it was made, and the mark. The marks are:

- `retire` a bench name, and `unretire` it
- `invalidate` a run, by its full uuid, and `revalidate` it
- `rename` a bench name

`retire` and `invalidate` require a non-blank reason; the undos take none.
The mark uuid is the request id, as a run's is its publication's, under one
`BEGIN IMMEDIATE`. A uuid already stored is answered `AlreadyApplied` when
the stored request is equal, and refused as a conflict when not, an invalid
request included. That lookup comes before any check but the uuid's own
shape, so a request a later mark undid still answers its replay rather than
being refused or applied again. Errors read as in Publication.
`Store::marks` returns a project's log in apply order.

**The fold.** What the marks mean is one fold over a project's log in row
order (`MarkView`): the renames in effect, the retired end names, the
invalidated runs, and each retirement and invalidation with the request it
came from. Admission checks a proposed mark against that fold and the runs
stored at that moment, and refuses as `Refused`. The fold applies every
accepted mark unconditionally and never consults runs, so a mark does on
every later read what it did when admitted. The fold's rules:

- **Renames** form chains resolved to their end (`MarkView::name`). A name
  is the source of at most one rename, and only a name the store knows (it
  has runs, or a mark in effect names it) can be renamed. Renaming onto a
  known name is refused, so histories never merge silently. The exception
  is renaming onto an ancestor in the source's own chain: that's the undo,
  and it cancels every rename on the path, so the view never holds a
  cycle. The no-merge check sees the runs stored when the rename commits. A
  run of the new name published afterwards, one already in flight
  included, joins the renamed history, since a publication has no identity
  but its name.
- **Retirement** belongs to an end name, and a rename never changes any
  run's visibility. A forward rename moves the retirement to the new end.
  An undo gives every name on the cancelled path a copy of it, each then
  unretired on its own. Retiring or unretiring a renamed name acts on its
  end. A run published later under a retired name is retired too.
- A run is **hidden** when it's invalidated or its resolved name is
  retired.

Admission refuses:

- a retirement of an unknown or retired name
- an unretire of a name not retired
- an invalidation of a run not in the project, or already invalidated
- a revalidation of a run that isn't invalidated

**Pairing across a rename.** The stored pairing key keeps the bench's
literal name and its contract (Derived, not submitted).
`MarkView::comparison_key` is a separate, view-dependent projection: the
stored key with its bench element replaced by the resolved name, its tag
and class kept, so two algorithms' keys still never meet. A
`bench-pair-v4` or `bench-pair-v5` key has its inner key projected and its
reset or stop procedure kept. The versioned codec preserves opaque historical keys as exact text.
A key with an opaque class cannot establish the wall kind for a summary or
the measurement class for rounds. `brokkr results --compare` groups a side's
runs by resolved name and comparison key under its selection's one view.
Every view shows the resolved name and discloses a differing stored one.
Anything read out of a run's stored config (its annotations) is read under
the stored name.

**Revisions.** Runs are inserted whole and never deleted, and marks are only
appended, so a `Revision` fixes one history. A revision is the highest mark
row and the highest run row a read sees: two bounds, since neither orders
the other's rows. A selection is made at one revision, in one read snapshot
with the marks it folds, and answers it. A second selection pinned to it
sees the same runs and marks whatever was written in between. A revision
past the store's current one is refused, since it would admit rows written
later.

## Reading

`Store::open_read_only` opens an existing store and never creates its file:
a missing file is `None`, which a reader treats as no history. A store at
the current version opens read-only and `query_only`. One on an older
version is migrated first, then reopened read-only. The migration uses a
writable connection opened without `SQLITE_OPEN_CREATE`, so a file removed
in between is an error, not a fresh store. Reads apply the version and
unstamped schema checks described in The migration chain. SQLite may make
the `-wal` and `-shm` files a WAL read needs.

The listing queries live here, not in the reader, so a results server
answers the same queries from the same SQL. `RunFilter` always names a
project, and selects by:

- uuid prefix
- commit prefix, of the full sha
- bench substring, matched against the run's resolved name (Marks)
- captured env
- a bound param's shape and exact keys in bound order
- literal invocation terms: brokkr's argv, every child's argv and
  environment additions, and the captured env, each element matched as
  stored rather than as JSON text
- whether the run has a result, or a clean tree
- the `--rounds` invocation whose id starts with a prefix
  (`invocation_prefix`), which only a scheduled run answers

Hidden runs are left out unless `hidden` is set. A uuid lookup sets it, so
a hidden run is still found by its uuid. `Store::select` answers a
`Selection`: the uuids, the revision it was made at, and the `MarkView` in
effect there, which a reader resolves every run it shows against.
`has_runs` and `elsewhere` count every run, hidden or not. A selection with
omitted prefixes can list the whole project. Prefixes are literal strings so
short and nonmatching probes can use the same lookup. The client caps table
and lookup display after selection, preserving the exact candidate count.
Comparisons need both candidate sets before pairing. This keeps the whole
set under one revision without a separate pagination contract.

Every listing is in one total order, newest first by `started_unix_ms` then
uuid, never by insertion, since a publication may arrive late or be
replayed from another client.

**Whole runs and summaries.** `Store::run` returns one run's document whole
with what the store derived (config digest, pairing key, result iteration).
A view of many runs reads summaries instead. A `RunSummary` is a projection
of the stored rows and never a document. It holds:

- identity, captured environment, build and params
- the outcome and the stored pairing key
- the procedure of the first recorded reset, and for an imported run the
  first `record.legacy.commit_resolved`
- for a completed run, its **result**: the wall it is ranked on (its
  measured child's or its block's), the verdict, and one `record.kv` entry
  when the read named one
- for a scheduled run, its invocation, slot, phase and `plan` row

It leaves out the config text and the plan, which many runs share, and all
evidence. A summary checks only the rows it reads: it fails without its
result's iteration, while a gap elsewhere fails only the whole read.
`Store::plan` returns the plan of a `plans` row.

`Store::summaries` takes uuids and answers a leading part of them, in that
order. It stops at 256 runs, at a uuid the store doesn't hold, and before
the run that would take the encoded answer past 8 MiB. The first run is
answered whatever its size, since a verdict or failure reason has no bound
of its own. A reader asks again from where the answer ended. An empty answer
means the store doesn't hold the first run asked for. The count bounds the
runs one request reads, not the time they take. Runs are immutable and the
uuids come from one selection, so the requests need no pin.

Two runs pair when their stored pairing keys are equal. The algorithm tag is
inside the key, so rows of two algorithms never match; a reader that needs
the tag reads it from the key. Comparison folds the candidates' summaries as
they arrive and reads whole only the runs it shows.

## On the wire

`wire.rs` is the contract a results server and its clients share, with no
HTTP in it. There's one route:

- **`POST /bench`** takes one request and answers it.
- **`GET /bench`** answers the server's identity without touching the
  store: `server`, `version`, `protocol`, and an echoed `probe`. From
  `brokkr-results-server` it also has `build`, the executable digest, and
  `stamp`, its build stamp, when it has one.

`wire::Identity` checks the fixed server name and numeric protocol in the
JSON object. Clients ignore extra fields and interpret optional fields
according to their purpose. The version banner prints the reported
protocol and interprets the stamp when present. Deploy checks the current
protocol, its echoed probe and a 32-digit hexadecimal build.

Clients send the `brokkr-bench-protocol` header naming `PROTOCOL_VERSION`
on both methods. Every service response names its protocol in that
header. The identity route also accepts health checks without the header.
The client requires one matching protocol header for exchanges and uses
the identity body to read the version banner across versions. The client
and deploy share GET construction. The user-wide base URL appends the
route to its path prefix. Deploy takes the full endpoint.

**Requests and answers** are externally tagged, so a large document decodes
in place rather than being buffered to find its tag. The kinds:

- `publish`: a whole `RunDocument`. Its uuid is the request id, as in
  Publication above.
- `select`: a `RunFilter` and an optional revision to pin it to, answered
  `selected` with a `Selection`.
- `run`: a uuid, answered with a `StoredRun`, always whole, or null.
- `summaries`: uuids and a `record.kv` name or null, answered with the
  `RunSummary` of a leading part of them (Reading, above). A result's
  `metric` is null when no name was given. Otherwise it is `missing`,
  `non_numeric` or the `number`.
- `plan`: the `plan` of a scheduled summary, answered with the plan or null.
- `has_runs` and `elsewhere`: each answered by the variant of its name.
- `mark`: a `MarkRequest`, answered `marked`. Its uuid is the request id,
  as in Marks above.
- `marks`: a project, answered with its log.

Protocol 17 requires object acknowledgements and rejects extra fields in a
build phase. It encodes each `RunFilter.params` entry as a pair of a name and
either a JSON string for a scalar or an ordered array of strings for a
collection. A scalar and a one-key collection are distinct filters.
Protocol 18 adds `summaries` and `plan`, and `run` no longer reads a run
without its children. Protocol 19 adds the `stop` of a stop marker ending.
Protocol 20 adds the evidence's `delivery`.

The server answers a successful publication with
`{"published":{"uuid":UUID,"outcome":"stored"}}`, or `already_stored` on
replay. The `marked` answer uses the same shape with the mark UUID and
`applied` or `already_applied`.

A client checks that a `summaries` answer names the runs it asked for, in
order and of its project, that a run has a result exactly when it completed,
and that a result has a metric exactly when the client named one.
`wire::serve` decodes a body, executes the request on a `Store` and encodes
the reply.

**Strict, one protocol at a time.** Requests and answers refuse unknown
fields and require every non-optional one, in both directions; there are no
versioned adapters. Any change to how a request, an answer or a type inside
them (the run document included) encodes or decodes is a new
`PROTOCOL_VERSION`. The server refuses a POST naming another version as
`bad_request` and names both versions, so you upgrade client and server in
step.

`SHIPPED_PROTOCOLS` holds one fingerprint per version: the xxh3-128 of the
canonical encoding of a frozen set of fixtures covering every request and
answer kind and every failure kind. A shipped entry never changes, and a
test fails when the encoding no longer matches the last one. The
fingerprint sees only those fixtures' encoding, so a second test holds the
accepted input language. That test checks that brokkr refuses:

- unknown fields, at the top and nested
- a missing required field
- an out-of-range integer
- an unknown request kind

The route, the header and the request cap are pinned outside any version,
since a client of any version must find the server.

**The failure envelope** is the one tolerant shape, and its meaning is
stable across protocol versions, since a client meeting a server of another
version must still read the refusal. The shape is
`{"error": {"kind", "message", "applied", "retry"}}`:

- `retry` is required.
- `applied` is present, and `false`, only when non-application of this
  attempt is proved.
- Extra fields, and kinds a client doesn't know, are tolerated.
- A duplicated field makes the envelope unreadable.

The kinds:

| Kind | Applied | Retry | Meaning |
| --- | --- | --- | --- |
| `refused` | false | no | `StoreError::Refused`: an invalid document. |
| `conflict` | false | no | `StoreError::Conflict`: uuid stored, other content. |
| `failed` | false | yes | `StoreError::Failed`: failed before any commit. |
| `commit_uncertain` | absent | yes | `StoreError::CommitUncertain`. |
| `bad_request` | false | no | Malformed, unknown kind, other protocol, no length. |
| `too_large` | false | no | Over `MAX_REQUEST_BYTES` (256 MiB). |
| `busy` | false | yes | At capacity, or the worker gone; never run. |
| `read_timeout` | false | yes | The body didn't arrive in time. |
| `wait_expired` | false or absent | yes | The server stopped waiting. |
| `internal` | absent | yes | Failed after the request started. |

Three rows need more than the table holds:

- `commit_uncertain` means the commit itself errored.
- `wait_expired` has `applied: false` only when the request was withdrawn
  before it started.
- `internal` covers a panic and an unencodable answer.

A client reads the envelope through `Failure::classify_attempt`:

- `applied: false` proves this attempt unapplied.
- `applied: true` is no value the protocol uses, and reads as uncertain.
- A known kind whose `applied` or `retry` contradicts the table proves
  nothing, and reads as uncertain.
- An unknown kind is read by its `applied` and `retry` alone.
- The client uses the envelope's `retry` value and includes its kind and
  message in the diagnostic.
- A body without a well-formed envelope (a proxy's page, straumr's
  refusal of malformed HTTP, a truncated answer) leaves application
  uncertain. The client uses the status to decide whether to retry.

**What a client owes the contract.** `applied: false` speaks for that
attempt only. An uncertain attempt can still commit after a later refusal.
A complete acknowledgement with the current protocol header, the expected
variant and the request UUID settles the write. A malformed acknowledgement
or a truncated body leaves the outcome uncertain. A body read failure
keeps its cause in the diagnostic.

**brokkr's client** (`src/bench/remote.rs`) applies these rules:

- A current, consistent failure envelope supplies evidence for that
  attempt. When that evidence is unavailable, status guides retries.
  Among 4xx responses, only 408 and 429 may retry by status alone.
- Failure to resolve or establish the connection or proxy tunnel can
  prove non-application. An exchange whose request may have left the
  client stays uncertain. Each attempt uses a fresh connection.
- Remote reads and probes use a 20s deadline and at most six attempts.
  Remote writes use 120s and at most eight attempts. Each attempt uses
  the remaining time for the whole exchange, including the response body.
  Backoff begins at 250 ms and counts against the same deadline.
- A pending stop ends retries once the attempt in flight returns.
  A run interrupted during measurement still gets its initial attempt.
- **Before a run is measured**, `brokkr bench` probes the server
  (`GET /bench`, with the server name and protocol checked), as it opens
  the local store first. An unreachable server, an invalid identity or a
  different protocol fails the command before anything is built. A
  successful probe proves reachability.
- **Reads** are retried without a latch, since they're idempotent, and a
  200 whose body doesn't decode as the expected answer is final. For a
  `select` with a UUID prefix, brokkr refuses the reply if any UUID falls
  outside that literal prefix, with ASCII case ignored in the prefix.
- **Table, comparison and invocation reads** ask for the summaries of what
  they selected, up to 256 runs in each request. An invocation read then
  asks for the plan of its first run, and for each other plan a run refers
  to until one disagrees. It asks for none when its prefix matched several
  invocations.

**The remote outbox** stores private files under the per-user data
directory, beside `bench.db`. Each file begins with the outbox format
and canonical destination, followed by the exact publication request bytes.
brokkr syncs the file and directory before sending. After a matching
acknowledgement it removes the entry. A crash after commit can leave an
entry that replay will safely settle. When every attempt of a replay is
refused, the error still calls the run's outcome unknown, since the refusals
say nothing about the first send. Replay is explicit, by UUID from the same
project with the original results server configured.

The runner budgets the entire encoded publish envelope against
`MAX_REQUEST_BYTES`. It checks fixed evidence before measurement and
charges each finished iteration and newly requested module sources before
retaining them. A run that outgrows the budget is stored as a failure with
the admitted prefix. Local runs keep their existing collection rules.

The same latch serves the local store. brokkr classifies a `StoreError` by
the kind it would travel as (`Kind::of`), so a local `Failed` is retried,
and a final error after an uncertain attempt ends the publication
uncertain. That error names the latest uncertain attempt by number, the
final failure when it came from a later attempt, and why the retries ended:
a non-retryable failure, a stop, or the spent retry budget.

**Marks** (`src/bench/marking.rs`) are written under the same latch and the
publication policy, as one request minted once per command. Every attempt
sends the same uuid, time, host and encoded bytes. A local `Applied` or
`AlreadyApplied`, or a remote acknowledgement with the mark UUID, settles
it. Running the command again mints a new UUID. The current state can show
a mark's effect while an uncertain attempt may still commit. A local mark
needs an existing store (`Store::open_existing`, which never creates the
file). It prepares the same writable connection it opened. With no file,
nothing has been published to mark and the command fails.

## The migration chain

`schema.rs`'s `MIGRATIONS` owns the schema. Step N takes `user_version` N to
N + 1, and every pending step applies under one `BEGIN IMMEDIATE`, the stamp
re-read inside it. A shipped step never changes, since every store and a
server replay the same chain. A schema change is a new step, and the
frozen-step test pins each shipped step's text by digest.

Sample columns are spelled out in the step that adds them. A test holds
them to the store's sample fields and those to the sidecar's, so a new
`/proc` field needs a new step. A writable open validates the application
ID, version and historical schema as described in
[SQLite store lifecycle](measure-harness.md#sqlite-store-lifecycle). It
requires WAL and records the application ID with the migration stamp.
An older bench store reached by a query upgrades through an existing-file
write connection before reopening read-only.

Tables are `STRICT`. The checks that tie an outcome to its result,
failure and verdict columns are in the schema as well as in validation.

Step 17 is the one step that rewrites rows. It moves each run's plan text to
`plans` as it was written, without reading what the text means. The stored
plan reader expands a flat build list into one row per workload, while the
wire and new writes use the build matrix. Reads and publication replays both
go through that reader, so every published run reads back and replays as the
document it was. A row with no plan object to move stays as it was, and only
a read of that run can fail.
