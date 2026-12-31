# brokkr results

`brokkr results` queries the current project's script-bench runs (`brokkr
man bench-config`) in the bench store, the configured results server or else
the per-user `bench.db`. This page covers the store, filters, the table, a
single run, `--json`, hotpath reports, `--compare`, `--invocation`, marks and
the imported legacy history.

The sibling command `brokkr sidecar` reads a script-bench child's samples,
markers and counters from the same store (`brokkr man measure`).

## Store

The bench store is one per-user SQLite file,
`$XDG_DATA_HOME/brokkr/bench.db`, shared by every project and every clone of
it. `results` shows the runs whose project is the one detected here.

brokkr opens the store read-only and never creates it. A store on an older
schema is migrated in place first. A store stamped newer than this brokkr,
or a file at that path that isn't a bench store, fails a query that reads
it. brokkr names the file in the error. With no data home to name the store
in (neither `XDG_DATA_HOME` nor `HOME`) there is no store, and `results`
reports `no results yet (run a benchmark first)` on stderr. The mark flags
(see Marks) write to an existing store. The command can record a row in
global command history.

With `results_server` set in the user-wide config (`brokkr man config`),
the runs come from that server instead, and brokkr doesn't open the local
file. A server that can't be reached, or answers what it wasn't asked,
fails the command naming the server: an unreachable history is not an empty
one.

brokkr retries a request that may succeed on a repeat, with a short growing
pause. Each request has up to six attempts in a shared 20s window.
Each attempt gets the time left in that window.

For a table, a comparison or an invocation, brokkr selects the runs, then
requests their summaries, many in one request. A summary has what a row
shows and none of a run's samples, records or stored config. brokkr reads a
run whole only to show it in full or to compare it.

Report data goes to stdout. Notices such as omitted matches go to stderr.

## Filters

Filters combine with AND. Only the table accepts `--commit`; a uuid lookup
and both sides of `--compare` accept the others. A filter a run can't answer
excludes it:

- **`--commit HASH`**: a prefix of the run's full commit sha, ASCII case
  ignored.
- **`--command SUB`**: a literal substring of the bench name, ASCII case
  ignored, so `check` matches `check-refs`. It matches the name a rename
  resolves the run to (see Marks), not the one it was stored under.
- **`--env NAME=VALUE`**: a captured variable, matched exactly. Repeatable.
- **`--param NAME=VALUE`**: a bound param, by shape and keys. Repeatable.
- **`--grep TERM`** and **`--grep-v TERM`**: literal substrings of the
  run's invocation. Repeatable.

`--env` excludes runs missing the variable entirely. For an A/B where one
arm is defined by an unset variable, record an explicit baseline value
(`=0`) on the off runs rather than relying on absence, or use `--grep-v`,
which can express absence.

Use `--param dataset=denmark` for a scalar key. Use `--param osc=12,10`
for a collection with those two keys in bound order. Write a JSON array for
a one-key or empty collection, or when a key contains a comma. For example,
`--param 'osc=["12,10"]'` matches a collection whose only key is `12,10`,
and `--param 'osc=[]'` matches an empty collection. Use `--param name=`
for an empty scalar key, or a JSON string such as `--param 'name="12,10"'`
for a literal scalar key containing a comma or starting with `[` or `"`.
Each arm of a fan-out is a run of its own, so `--param` picks arms apart.
`--param` is case-sensitive, since keys are data.

`--grep` and `--grep-v` search these sources at once:

- each element of brokkr's argv
- each element of every child's argv
- each child's environment addition
- each captured variable, as `NAME=VALUE`

The last source is the point: an arm gated by an environment variable
appears in no argv at all, so `--grep LAYER_STATS` is the only way to select
it. In the style of `git log --grep`, every `--grep` must match and any
`--grep-v` hit excludes the run. They compose, which makes the awkward A/B
case expressible:

```sh
brokkr results --grep apply-changes --grep-v uring
```

That selects the arm distinguished only by an absent flag, which neither
`--grep` alone nor any `--env` filter can say.

Two more flags cap the output:

- **`--limit N`**: caps runs in the table and uuid-prefix views, and
  comparison pairs in `--compare` (default 20). brokkr forms compare pairs
  before applying the cap, and reports how many matching runs it omitted.
- **`--top N`**: caps the functions shown in hotpath reports (default 10,
  `0` for all).

## Redaction

Before storing a run, brokkr redacts recognized credential-bearing argv
values and captured environment values, including URL credentials and
sensitive URL parameters. Only a credential name is redacted: `--token`,
`API_KEY=`, `--env PASSWORD=...`, an `Authorization` header. Ordinary
`--env` arms and paths are kept, so pairing and `--grep` still see them.

Global command-history argv uses the same credential rule and also hides the
value of its `--project-dir` option. Rows recorded under the broader
credential rule may already show `<redacted>` for ordinary `--env` values;
those values can't be recovered, so the stored redaction stays.

## Table

Bare `brokkr results` lists runs newest first by start time, then by uuid,
so the order is total whatever order runs were stored in, and shows at most
`-n` of them. Each row has these columns:

- uuid
- start (UTC)
- the commit's first nine digits (`-dirty` for a run of a dirty tree; see
  Legacy history for `(unresolved)`)
- the bench, as renamed (`concat (as cat)` for a run stored as `cat`)
- the result: the fastest iteration's wall at microsecond precision, a
  marked `measured` call's wall for a run that marked one, or `failed` or
  `interrupted` for a run without one
- its params
- a verdict column, when some run has a verdict other than nil
- an env column, when some run captured variables
- a `hidden` column, when some listed run is hidden (`retired`,
  `invalidated`, or both; see Marks)

Every attempted run is listed, failed and interrupted ones included, unless
a mark hides it. With no match it reports `no matching results`.

## Run IDs

brokkr prints a run's uuid as its first eight characters, or as many more as
it takes for no other run of the project to start with them, hidden runs
included. The id of a `--rounds` invocation is shortened the same way, among
the project's invocations. Any command that takes a uuid prefix takes what is
printed.

Runs are never deleted, so a short id never comes to name another run of the
store it was read from. A run published later can share it, and a prefix that
names several runs is refused or lists them.

These print whole ids:

- a list of the runs or invocations an ambiguous prefix names, except the
  table, which gives each as many characters as it needs
- a run not known to be stored, or another project's
- the invocation in a single run's lookup
- `--json`

If brokkr can't read the other runs' ids, a view prints whole ones too.

## Lookup

A uuid prefix matching exactly one run prints that run as a labelled block.
A uuid finds a hidden run without `--hidden`. A prefix matching several runs
prints the table. A prefix that names no run of this project but names
another project's says which project it belongs to. An empty prefix is
refused rather than matching every run.

The block's run-level fields are these, in order:

- **Identity**: the bench as renamed, with the name it was stored as when
  that differs.
- **`hidden`**: one field per mark hiding the run: what, when, on which
  host, why, and the mark's uuid.
- **`invocation`** shows `brokkr results --invocation ID` for a run from
  `brokkr bench --rounds`, including a failed or interrupted build.
- **Params**: each value with its `from` path and file digest.
- **Outcome and result**: the outcome, the result's wall with every
  iteration's in execution order, and its verdict (nil, or the string
  quoted, so `""` stays visible). When the run marked a measured call, each
  wall is that call's, said so, with the block's wall beside it in the
  iteration lines and the child flagged `(measured)`.
- **Host and conditions**.
- **`history`**: the latest eligible command from the history snapshot at
  run start, its age, and when `fstrim.timer` last fired. The display skips
  either entry when its timestamp follows the run start.
- **Captured env**.
- **Build**: as asked for and as resolved, with the root `Cargo.lock`'s
  source and, for a regular lockfile in a managed layout, its digest after
  the build (`brokkr man run`, `--commit`).
- **`rustflags`**: for a bench with `rustflags` (`brokkr man bench`, The
  build): the resolved tokens and how they were injected (the env variable
  and the whole value cargo received, or the `--config` arguments), or that
  the build stopped before they were placed.
- **Config digest and brokkr's argv**.
- **`sidecar`**: when some iteration launched a child, the `brokkr sidecar`
  invocation that reads its samples, markers and counters (`brokkr man
  measure`, Script-bench children).

Then come the iterations, each with its outcome and its host lines:

- the sampled device
- the gap from the cell before it
- its starting `Dirty` and `Writeback`
- a `block` line of their peaks from the start of `bench()` to the
  post-block reading, including record extraction, with the device's writes,
  discards and mean block-layer write wait per completed request
- or, when the block window is unavailable, an `around` line from the start
  and end readings, setup and extraction included

Each figure is `?` or left out when its readings can't give it. The block
window uses the boot clock at both ends, which includes host suspend time.

Each child of an iteration shows:

- its start offset, lifetime, ending and argv, and what its capture kept and
  lost. For a child stopped at a marker, the ending adds its wall to that
  marker (`brokkr man measure run-lifecycle-stop-markers`), which a run stored
  by an older brokkr doesn't have.
- for a `program` call, the executable it ran and that file's digest, or why
  it wasn't read
- for a call marked `hotpath`, its stage, occurrence and capture status
- for a child whose stderr was kept, its size and state and the last lines
  of its stored tail: at most 10 lines and 2000 characters, control
  characters escaped
- for a call that prepared inputs, its page-cache account: the procedure,
  the scan interval before launch, and each file's mode, paths and resident
  bytes of its size

A `--hotpath` run says `measured hotpath`, an `--alloc` run `measured
alloc`. The block ends with the result's `record`, one entry per line as
compact JSON; for a run without a result, each extracted iteration's record.
See Hotpath reports for the display of `record.hotpath`.

## JSON

`brokkr results UUID --json` prints the one run the prefix names, hidden or
not, as a JSON document on stdout, for a project tool to read and gate on. A
prefix naming no run, or several, fails the command. `--json` conflicts with
filters, `--top` and `--limit`.

The document's `schema` is `brokkr-results-run` and its `version` is an
integer. A change that would make a reader misread the document raises the
version, so a tool should refuse one it doesn't know. A new field beside the
others doesn't raise it.

Top-level fields:

- **Identity**: `uuid`, `project`, `bench` (as renamed), `stored_bench`,
  `commit`, `commit_resolved`, `dirty`, `hostname`, `started_unix_ms`, `measurement`.
- **`build`**: `target`, `profile`, `features`, `default_features`,
  `resolved`, `artifact`, `artifact_synthetic`.
- **`outcome`**, **`iterations_requested`**, **`pairing_key`**.
- **`hidden`**: one entry per mark hiding the run, with `by` (`retired` or
  `invalidated`), `mark`, `at_unix_ms`, `hostname` and `reason`.
- **`result`**: `null` for a run without a result; otherwise `iteration`
  (its index), `wall_us`, `wall_of` (`block`, or `measured_child` for a run
  that marked a measured call) and `verdict`. This is the iteration the
  table and `--compare` use, so a tool needn't pick a best of N itself.
- **`iterations`**: in execution order, each with `index`, `result`
  (whether it is the result iteration), `outcome`, `wall_us`,
  `result_wall_us`, `record` and `children`.
- **`document`**: the stored run document whole, every sample, record and
  host reading included. Its own `format` field versions it.

Each child has `index`, `program`, `argv`, `measured`, `wall_us`, `ending`,
`exit_code` (`null` unless it exited), `samples` (the sidecar sample count),
and `peak_rss_kb` and `peak_vm_hwm_kb`, the largest `rss_kb` and `vm_hwm_kb`
over its samples, `null` with none. Its `wall_us` is its lifetime. A child
stopped at a marker has the wall to it in `ending.stop_marker.stop.wall_us`,
and `stop` is absent in a run stored by an older brokkr. The iteration's
`result_wall_us` is the one a measured child is ranked on.

## Hotpath reports

brokkr renders each report a marked call captured (`brokkr man bench`,
Hotpath capture) as column-aligned function and thread tables, capped by
`--top`. Each is shown under its stage and occurrence, as `hotpath decode #1
(iteration 2)`: the result iteration's, or for a run without a result every
iteration's. A report with nothing recognizable is named instead.

A script may also put a report into `record.hotpath` itself, which brokkr
never does. brokkr renders it the same way. When nothing is recognizable,
brokkr shows compact JSON with a note if it fits within 2048 bytes and
names the size limit otherwise. `--json` still includes the full value.
A partly recognized report renders what was recognized, and says how many
sections and rows it skipped as malformed.

## Compare

Under `--compare A B`, each side is the completed runs of a clean tree whose
commit starts with that prefix and that pass the filters. A dirty run never
stands for a commit, and a run without a result never pairs or compares.

Two runs pair when their stored pairing keys are equal, and brokkr compares
the latest run per key on each side. The key is the project, the bench,
every bound param with its keys and file digests in bound order, and what
was measured:

- the class: timing, `--hotpath`, `--alloc`, or incidental, a timing run
  that captured a report anyway
- whether the result is a marked `measured` call's wall or the block's
- the procedure of a managed reset (`brokkr man bench`, Trimming scratch), if
  the run recorded one
- how a stop marker's wall was ended, if the result holds one: the measured
  call was stopped at a marker, or any call was when none is measured

An older brokkr looked for a stop marker on its 100 ms ticks and at the
child's exit, and kept only the child's lifetime. Its walls can therefore
include a wait for the tick, and include the time to end the child. When the
result holds a stopped call, such a run pairs with other runs of its kind and
never with a new one. Both keep their numbers. To compare across that point, run the older commit again
(`brokkr man bench`, `--commit`).

Across a rename (see Marks), runs pair under the name the chain resolves
to: brokkr compares the stored key with its bench replaced by that name.
After `--rename cat concat`, runs stored as `cat` and as `concat` are one
history. A `stored as: A cat, B concat` line names the stored names whenever
either compared run's differs from the one shown.

Each wall in the table is one run's, never a median. When either side has
more than one run under the key, a line under the row says how many each
side's newest was picked from:

```text
  newest single run under this key: A 1 of 6, B 1 of 6
  recent --rounds invocations with results on both sides (brokkr results --invocation ID): 16c3a395, 7be01d22
```

The count is of the runs the comparison selected, so filters and marks
apply. The second line names the `--rounds` invocations with results under
the key from a commit on side A and a different one on side B, in one
workload. Each side's cells have the captured env, requested build and origin
of the run shown on that side. The line names up to six, those with the
newest such cells first, and counts the rest.

`--invocation` summarizes the whole invocation, with the runs this
comparison's filters left out (see Invocation for the medians and paired
differences it gives, and when it gives none). brokkr pools no median across
invocations, since a median of runs from different sessions or hosts can
show a change that no round measured.

Pairs are ordered by resolved bench and formed before `--limit` applies, and
brokkr announces the cap. What the key leaves out is named under the pair
rather than splitting it:

- **`brokkr differs:`**: the versions of brokkr that made the runs. For an
  imported run that is `legacy-import (results.db)` (see Legacy history),
  so the line also names a pair whose walls two different harnesses
  measured.
- **`config differs:`**: what differs between the stored configs, by dotted
  path, at most six entries. See the shown values paragraphs after this
  list. Two configs that don't both read as TOML, or both as JSON, are named
  by digest. The stored config is what the run was made from (`brokkr man
  bench`, Stored runs), so a moved setting shows as `config.PATH`, an edited
  script as `script.source` and a moved project root as `run.project_root`.
- **`annotations:`**: how the bench's `description`, `version`, `date` and
  `changelog` (`brokkr man bench-config`, Annotations) differ. See the
  annotations paragraph after this list.
- **`build differs:`**: the requested target, profile, features and default
  features, and the resolved bin and features; never the artifact digest,
  which differs across commits by construction.
- **`lfs pointers on A`** (or `B`): that side's `--commit` worktree held
  tracked files left as Git LFS pointers. The line shows an escaped preview
  of the first in path order and a count of any others. The build or script
  may have read pointer text. Silent for a run with none and for one that
  recorded nothing.
- **`root Cargo.lock differs:`**: both sides recorded the digest of the
  build root's `Cargo.lock` after the build and the bytes differ, with each
  side's source (`live`, `tracked`, `seeded` from the live tree, `retained`,
  `fresh`). It says the file differs, not that a dependency version did: a
  workspace package's own entry changes it too. Silent when either side
  recorded no digest (an unmanaged layout, no file, an older run).
- **`rustflags differ:`**: the sides' `rustflags` recipes or their injection
  differ. Each side's tokens and injection are shown, a side without one as
  the plain build: a layout pin against no pin, or an inherited `RUSTFLAGS`
  that changed under the same tokens. Pairing ignores it, since the flags
  may be what is compared.
- **`executables differ or were not read:`**: see the executables paragraph
  after this list.
- **`page-cache preparations differ:`**: when either side prepared inputs
  `cold` or `warm` (`brokkr man bench`, Page cache) and the sides' sequences
  differ. A sequence is, per iteration, each child in launch order with its
  measured mark and each prepared file's mode and paths, or `none`; each
  side shows its distinct sequences. Resident counts and scan times are
  observations and never compared.
- **`unmeasured calls stopped differently:`**: both sides stopped calls at a
  marker around the measured one, and an older brokkr stopped one side's. The
  results still compare, but not those calls' own walls.
- **`host:`** and **`env:`**: hostname, memory, governor and kernel, and the
  captured variables. The same numbers mean something different across a
  governor change, and a comparison that hides that is worse than none. A
  `host:` line also names, from each side's result iteration (`brokkr man
  bench`, Stored runs), where its starting `Dirty` and `Writeback`
  differ and where its gap from the cell before it differs: the
  predecessor, the elapsed time, and what the device wrote and discarded in
  the gap. The comparison shows differing gauges in KiB and elapsed times
  in microseconds. It prints a predecessor whole unless it is a stored run
  of this project (see Run IDs), and marks a missing trace on either side.
- **`verdict:`**: the results' verdicts differ, nil against `""` included:
  the sides measured different answers.
- **`record:`**: what differs between the result records, by dotted path, at
  most 40 entries, the record's own `hotpath` aside. See the shown values
  paragraphs after this list, and Legacy history for an imported run's
  record.
- **`shown in part, whole under brokkr results UUID --json:`**: the ids of
  the compared runs, when the `config differs:` or `record:` line
  leaves out part of what differs.
- **`hotpath captures unpaired:`**: a stage and occurrence one result
  iteration captured and the other didn't.
- **`record.hotpath:`**: which side has the report if only one does.
- **Reports on both sides**: brokkr prints a function diff after the
  comparison for each matching capture and for `record.hotpath`. If brokkr
  can't read a report, it names the report and side under the pair instead.
  It also names the report there if neither side has function rows.
- **`other runs under this key with a different env, build or origin:`**:
  how many runs each side holds under the key whose captured env, requested
  build or origin (imported, or a script bench's) differ from the compared
  one, naming the newest: an arm the row collapsed. A run on one side only
  gets this line too. Two brokkr versions of
  script runs are one origin. The requested build includes the resolved
  `rustflags` additions in order. An empty recipe adds the same flags as a
  plain build. The comparison reports placement differences separately.
- **`older pair with equal captured env and requested build:`**: when the
  compared pair differs in either or in origin, the pair under the key whose
  older run is latest among pairs equal in all three. It says `both
  imported` for an imported pair, and `both script runs` when a compared
  run is imported and this pair isn't. The line has the pair's walls and
  its own brokkr, build and host differences, and names an imported commit
  that never resolved. A pointer within the query, never a substitute for
  the pair shown.

The `config differs:` and `record:` lines show values as `PATH A -> B`,
`+PATH = B` for one only B has and `-PATH = A` for one only A has. Control
characters, newlines included, are escaped. Numbers compare as they are
shown, so `1` differs from `1.0` and `0.0` from `-0.0`. Each value takes at
most 80 characters:

- **A value that fits** is whole.
- **A longer changed value** is an excerpt that starts just before the first
  difference, with `...` where it was cut. More may differ after it.
- **A longer value on one side only** is cut at its end. In a record, a
  table that doesn't fit is listed by its members instead.

A list that both sides have is one value if it fits on both. Otherwise,
brokkr sets aside the items that are equal at both ends and shows the rest
by index, counting from zero: `ids[3] 5 -> 6`, or `ids[1..3] [1,2] ->
ids[1..4] [9,8,7]` when the number of items changed. The end of a range is
not part of it.

When more entries differ than a line shows, each part of the config or
record that changed takes a slot in turn, and brokkr counts the rest as
`+N more`.

The `annotations:` line reads each side's stored config on its own, under
the name that side was stored as: `version 2 -> 3`, `date ... -> ...`, a
description added, removed or changed, and a changelog added, removed or
changed with its entry counts, any edit to an entry counting. A field
brokkr would refuse today is named `(invalid: why)` whenever either side
holds one, the same on both sides or not. A side whose stored config can't
be read is named unreadable, with what the other side holds. The line is
descriptive only: brokkr claims no cause for the numbers from it. When both
runs share a stored bench name, the same changes count among the
`config differs:` paths. Across different stored names, that line can show
the removal of one bench table and the addition of another instead.

The `executables differ or were not read:` line names, by path, each
external program a `program` call ran (`brokkr man bench`, `binary_with()`)
whose observed digests differ between the sides, that one side never ran,
or that either side couldn't read. An unread file is no evidence it stayed
the same: a system `lua5.4` upgraded between the runs shows here. Every
iteration's observations count, so a program that changed mid-run lists
both digests. brokkr compares a path as resolved, its `.` components
dropped, so a program reached through a different directory on `PATH` is a
different path.

A run on one side only gets a row. If the other side has a run of the same
resolved bench, a line names its latest such run and any differing stored
name. A run that differs in nothing but how a stop marker's wall was ended is
named first, as the `latest otherwise equal` one.
The line lists every identity difference from that run: a param bound on one
side only, a collection against a scalar, values differing in key, order or
digest, a different measurement class, walls to a stop marker ended
differently, or keys of different pairing algorithms. It is a candidate for why the run has no partner, not proof.

Under `--hidden`, a hidden run takes part as any other. brokkr compares the
newest run per key whether hidden or not, so a hidden run can stand in for
an older visible one, and a `hidden on A` or `hidden on B` line names the
compared run and the mark hiding it.

With no run on either side, it prints `(no results)`.

## Invocation

`--invocation ID` summarizes one `brokkr bench --rounds` invocation
(`brokkr man bench`, Rounds), named by a prefix of its id, on the plan its
runs have. brokkr reads every run of it, hidden or not, at one revision. A
filtered cell would read as missing, so row filters, `--top`, `--limit` and
`--hidden` conflict with `--invocation`.

A prefix naming several invocations lists them, and one naming none says
so. brokkr refuses these as not one invocation's runs:

- runs that disagree on the plan
- two runs for one slot
- a cell of a build stored as failed
- cells of one build recording different builds, including differences in
  commit, checkout or dirty state
- a cell after the stop a run records
- two runs recording a stop

A plan stored before builds were per cell, with one build per competitor,
reads as that build in every workload.

The summary's header names these:

- the benches, start and host, the axis, rounds and workloads
- each competitor with its commit and, when every workload runs the same
  builds, its build. When a competitor's builds come from different commits,
  every commit is listed with the builds made from it
- each build's `rustflags` tokens, as its failed build run or first cell
  recorded them; a build no stored run records, none of its cells having
  run, is named as unknown
- builds of one tree (checkout and commit) whose root `Cargo.lock` digest
  differs from the first build of that tree to record one, and, with
  several builds, those that recorded none
- each build that failed or was interrupted
- how many runs a mark hides, and whether a cell ran a dirty tree

Then, per workload, headed with its builds when they differ by workload:

- each competitor's median result over its cells with a result (an even
  count's middle two averaged, rounded down), against the rounds planned
- each later competitor against the first, over the rounds where both hold
  a result: how often it was faster, slower and tied, of how many, and the
  median paired difference

brokkr skips comparisons within a workload when results differ in pairing
class, measured call versus block wall, or reset procedure (including
trimmed against untrimmed). The summary says why.

Use `--metric kv.NAME` to compare a numeric field from each run's result
iteration in its original units. For example, compare the time per operation
that the bench records in microseconds with this command:

```sh
brokkr results --invocation 16c3a395 --metric kv.warm_record_avg_us
```

brokkr treats everything after `kv.` as one key in `record.kv`. Zero counts.
brokkr lists missing and nonnumeric fields by competitor and round. Each
competitor's median includes all its numeric values. A round counts toward
the paired comparison only when both competitors have a number.

For a metric, brokkr reports lower, higher and tied counts. The paired
difference is the later competitor's value minus the first competitor's
in the same round. Metric medians keep the fractional part when averaging
the middle two values. brokkr keeps integer records exact. If a floating-point
difference overflows, brokkr reports the paired median as unavailable and
still counts the round by direction.

The summary ends with the params whose files or `from` path differ between
competitors under the same key, the competing param aside, and a param bound
on one side only named so. Then each planned cell without a result: failed
or interrupted (with its run), blocked by a failed build, not run because
the invocation stopped at a run it names, or absent, which says nothing of
why (a crash, a publication still in doubt). The summary is derived, never
stored.

## Marks

What is said about runs after the fact is stored in the bench store beside
them. It is never in `brokkr.toml` and never an edit of a run, so it holds
locally and through a results server alike. The mark flags are these:

- **`--retire NAME --reason TEXT`**: retires a bench name. Its runs, and any
  published under it later, are left out of the table and `--compare`. You
  may then delete the bench from `brokkr.toml` and its runs stay hidden.
  Refused for a name the store doesn't know or one already retired.
- **`--unretire NAME`**: undoes it; refused for a name not retired.
- **`--invalidate UUID --reason TEXT`**: invalidates one run. It is left out
  of the table and `--compare`, and a uuid lookup still shows it, marked.
  Refused for a run already invalidated.
- **`--revalidate UUID`**: undoes it; refused for a run not invalidated. A
  run of a retired bench stays hidden.
- **`--rename OLD NEW`**: renames a bench; see the next paragraph. Takes no
  `--reason`.
- **`--hidden`**: lists and compares hidden runs too, each marked.

After `--rename OLD NEW`, runs stored under OLD, or under any name renamed
to it, list, filter, pair and compare as NEW. You can then rename the
bench's table in `brokkr.toml` without orphaning its history. OLD is the
name its runs resolve to now: after `a -> b`, rename `b`, not `a`. A name is
renamed at most once. A run published later under NEW joins the renamed
history.

`--rename` is refused for a name the store doesn't know, and onto a name it
knows (one with runs, or named by a mark), so histories never merge
silently. The exception is a rename onto a name renamed into OLD: that is
the undo, and it makes every name on the path its own bench again. Renaming
back undoes a rename, so there is no `--unrename`. A rename never changes
what is hidden: a retirement follows it, and an undo leaves each name of the
path retired as the end was.

A mark flag takes no other option. It prints the mark it recorded, not what
is visible now: an unretired bench's invalidated runs stay hidden. brokkr
retries a mark as it does a publication. One whose outcome stays unknown
says so, and running the command again is a new request rather than a retry
of it. A local mark needs a bench store to exist and never creates one.

The UUID of `--invalidate` and `--revalidate` is a prefix, as for a lookup.
It must name exactly one run of this project, hidden or not, whichever flag
it is given to. A prefix naming several is refused with every full uuid it
names, and one naming none says so. brokkr fixes the run the prefix names
before it mints the request, and the stored mark has its full uuid, so a run
published later never changes what the request names. The recorded
invalidation prints the run's short id in its `--revalidate` hint. A mark
that failed, or may not have been stored, is named with its own uuid and
its run's, both whole.

## Legacy history

The bench store also holds the history of brokkr's retired typed
measurement commands, which wrote per-project `.brokkr/results.db` and
`.brokkr/sidecar.db` files that brokkr no longer reads. Each imported run
says what it is:

- **Bench**: `legacy-COMMAND`, or `legacy-COMMAND-MODE` for a `hotpath` or
  `alloc` run. Pairing doesn't look at where a run came from, so an imported
  run can pair with a script bench's timing run if that bench has the same
  name, or a rename joins the two, and the same params. `--compare` then
  prints `brokkr differs:`.
- **Version**: its brokkr version is `legacy-import (results.db)`.
- **Date**: it lists at its original time.
- **Result**: the wall the typed reader showed. A run whose iteration series
  doesn't give that wall has one aggregate iteration; the series is in the
  record.
- **Params**: the typed pairing inputs (`mode`, `input`, `arm`, `profile`,
  `features`, `env`), so typed arms that differ in one don't pair. `env` can
  be ambiguous, as described after this list.
- **Record**: the original row, its key-value pairs, iterations and hotpath
  tables, under `legacy`. `--compare` names a key-value pair by its key,
  whatever order the pairs are in: `legacy.kv.nodes.value_int 100 -> 90`. It
  counts the places where the old database's row ids differ and doesn't
  show them: `old row ids differ (57)`.

A `hotpath` or `alloc` run is stored as a timing run, so its class doesn't
say that its build was instrumented, in `--compare` or in JSON's
`measurement`. Its bench name and `mode` param do. A script bench it pairs
with may have timed an ordinary build.

The old rows recorded no requested target, and the import assumed default
features. Equal requested builds on two imported runs are therefore equal
only as far as the rows recorded them.

The `env` param is the run's `NAME=VALUE` pairs joined with newlines. If a
value has a newline in it, two different environments can give the same
`env`, and their runs can pair. The captured env keeps each variable apart,
so `--compare` still shows the difference on its `env:` line.

Several old runs could share one UUID, such as the two sides of a compare.
The import told them apart by timestamp, command and wall, and gave each a
new UUID. The old one is in the record.

Old runs with one UUID that also agreed on timestamp, command and wall
counted as copies of one run. The store can therefore have one side of a
compare without the other. The stored side can keep the old UUID, and a
sidecar capture under it may be from the missing side.

Some old rows recorded an abbreviated commit that the import couldn't
resolve to a full one. brokkr shows those digits as `ab12cd3 (unresolved)`,
or `unresolved` alone when the row had none. JSON keeps the zero-padded
stored key in `commit` with `commit_resolved` false.

`--commit` and both sides of `--compare` match that stored key, so a prefix
no longer than the recorded digits finds the run and a full sha doesn't. A
comparison adds an `imported commit on A` (or `B`) line for such a run,
since nothing confirms that it ran the commit you named.

When the import substituted a digest of `legacy:UUID` for a missing or
invalid binary digest, the build shows the artifact as unavailable. JSON
reports `build.artifact` as `null` and `build.artifact_synthetic` as true.

For a sidecar capture without a results row, the importer used
`legacy-sidecar-COMMAND-MODE`. It left off `-MODE` for `bench` or a missing
mode. The importer marked the run as failed with version
`legacy-import (sidecar.db)`. It has evidence but no result and never pairs.
The importer skipped captures without either a results row or a start time.

Sidecar evidence was thinned to the run-wide budget a script bench has,
split evenly between the run's children, with terminals and the stop marker
kept first. The loss flags cover that thinning and a capture the old store
marked as truncated. They don't show a capture the import left out whole,
which can be the case when:

- The run has one aggregate iteration, which keeps the capture of the
  recorded best iteration, or the only capture there was. Captures of its
  other iterations are left out. With several captures and no usable best
  iteration, all of them are.
- The run has its iteration series, and a capture belonged to an iteration
  with no recorded wall.
- Several old runs shared the capture's UUID, so it belonged to no one run.

An imported run with no children, or with fewer than it had iterations, may
therefore have had more sidecar evidence than the store shows.
