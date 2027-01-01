# Build profiling

Run `brokkr profiling` to see where checks could be shorter, then the
planned integration tests and test helpers. Use `show` for one command
and `fanout` for the cost of a change. Both the default report and
`fanout` plan a full Rust check without compiling.

## Shorter checks

Run `brokkr check` on a clean tree. Repeat until at least three full
checks pass without rebuilding. The first run can build the project
and teach brokkr how long the tests take. Use the same checkout, host
and profile each time. To investigate a named profile, pass
`--profile NAME` to both commands.

Brokkr looks at the last five clean, successful warm checks for this
host and profile. Each needs a complete command recording, the test
plan and the runtime sample. These expire separately. Brokkr matches
the current lanes and build shapes, then compares checks with the same
recorded phases, script policies, test inventory and groups as the
latest match. Changes to scripts or external services can still affect
times. Check that the inputs still apply before editing `brokkr.toml`.

The summary includes the largest program wait and up to five leads.
Estimates must reach 500 ms in every run. A program must run alone
for at least 2s in every run. Use `--details` for all qualifying waits.

Read the first row as the largest lead in seconds per check. The times
are medians. The range gives the smallest and largest estimates across
the sample. A wait measures time you spent. You might recover only part
of it. Estimates can cover the same time. Try one edit at a time, repeat
the checks under similar load and compare the tests that ran.

The test phase includes doctests. Cargo build calls include planning
even when every output stays fresh. Those rows can overlap. Use
`brokkr profiling show` on a rebuild to compare the cost of compiling
with the time you spend running tests.

### Overlapping lanes

Brokkr replays groups of test programs with one shared slot budget.
It uses individual test times in listing order, the same grants and
launch priorities as a check, and the remaining program time at the
old grant. It counts each group's elapsed time once. The estimate
holds test times fixed. Contention, startup costs and different
thread counts can change them.

Set `overlap = true` inside each named entry's `parallel` table only
after checking independence. For a serial entry the report can suggest
a new table too. That allows tests in the same process to run together.
Check every profile that uses the entry. Keep the lanes adjacent with
the same budget. A doctest between them runs alone. Move it after
them only if the new order and the change in which failures stop
later work are acceptable.

A shared path warns you that two lanes launch the same test or support
program. Different paths can still access the same files. Check ports,
service accounts, cleanup and scratch paths, including fixed names
under `CARGO_TARGET_TMPDIR`. See `brokkr man sweeps parallel-overlap`
for the isolation requirements and failure rules.

Raising the budget can use more processor time for diminishing returns.
Nextest starts a process for every test. That gives isolation but can
cost more than running short tests together in one program. Measure
before changing either setting.

### Background scripts

For a slow independent `[[script_check]]`, try `stage = "background"`.
Brokkr considers pre-clippy and pre-test scripts with a median of
at least 150 ms. It estimates the time hidden if the scripts start together. It
allows the time in clippy and rustdoc for them to finish and charges
any remaining wait once. If background scripts already run, savings
stop when you would have to wait for them. Brokkr names the last
background script if it consistently holds up the check by at least
1s alone. Other work can hide more. Competition for resources and
refreshing metadata can cost time.

Keep a cheap early refusal in front. Check that the script can run
before a cold build and beside other scripts. A read-only script can
still need a file the build creates. Keep writes in private scratch
and retain `writes = true` where needed. Background failures can change
which error you see first.

### Long and empty programs

Brokkr measures how long the last program ran alone after its peers
finished, across the entire group. Check the named test first if it
accounts for at least half the program time in each run. More threads
can't divide a single test. Use `--details` for the longest timed tests,
lane times and counts of matching program and test names across lanes.
Different features can make those repetitions intentional.

An empty integration test needs a successful unfiltered listing with
no tests or benchmarks. The time covers listing the program, including
the ignored tests. Use `--details` to see more than three listings.
Check the program's feature gates before considering
`required-features`. See Test costs for the risks.

## Where the time went

Run `brokkr profiling show` in the same checkout for the latest saved
recording by start time. For a specific check, copy the
`brokkr profiling show ID` line from `brokkr check-history --details`.
Reading a recording takes no build lock.

Brokkr records `check`, `clippy`, `test`, `build`, `run` and `install`.
Audit, install previews and install name listings skip recording.
The first line gives the command's result code and recording ID. The code
says what brokkr decided before exit. A code of 130 alone can't tell
you whether a signal interrupted the process.

Work excludes lock wait. When another command supplies a shared result,
the wait includes waiting for that result. Only the runner records the
work it did. A recipient records its own work, including any early checks.

Each row counts a given instant once. Rows can overlap. The report shows rows
of at least 1 ms and two gaps. One counts time outside phases, activities
and lock wait. The other counts time inside measured phases that no
activity explains. Both include the effect of shorter measurements.
Lane, group and sweep boundaries alone explain no time.

A background script's phase measures the wait to join it. The activity
measures the script itself. Test runner invocations and nextest sessions
have separate rows. Brokkr doesn't time the application alone in `run`.
It omits counts it didn't observe. Artifact counts cover distinct sets
of output filenames Cargo reported during a check.

Brokkr times Cargo front-end calls from outside. Plan-only calls have
a separate row. A build call includes planning, even if Cargo reuses
every artifact. Brokkr can't split that time or see individual compiler
calls. A missing front end contributes no call.

Use `brokkr profiling show --json` for the timeline. Times ending in
`_us` count microseconds from command entry or give durations.
Only the direct parallel scheduler
reports individual program intervals. Inventory counts describe planned
executions. A missing listing or an empty selection can't establish that
a program contains no tests.

Brokkr records script names and sweep and lane labels from validated
configuration, plus built-in labels. It keeps up to 80 ASCII letters,
digits, dots, underscores or hyphens per label. Other labels, package
resolution keys and executable paths become digests. It also records
package, target and test program names from Cargo. Keep private data out
of these names. Brokkr omits command arguments, profile selections,
environment values, diagnostics, test names and program output.

Brokkr stops collecting events when the next one would exceed 8 MiB.
A nonzero `lost` counts dropped events. Treat those totals as incomplete.
After printing the result and releasing the lock, brokkr silently saves
one compressed file under `~/.brokkr/profiling`. Elapsed time excludes
saving it. A hard kill or failed save can leave a history ID without a
file.

At most once per hour the saving command also trims old recordings.
Across checkouts it aims to keep the latest 4,096 files within 14 days
and 256 MB. Abandoned partial files count too. Each pass examines up
to 512 entries in the profiling directory and 4,352 entries across
checkout directories. Files outside the scan can remain over budget.

## Test costs

The source scan counts distinct compiler outputs for the default check
profile. The summary shows up to three entries per section.
Use `brokkr profiling --profile NAME` to select another profile. Add
`--details` to see features, platform, Cargo hash and every sweep and
operation that requests each output.

The scan lists programs with no items and variants whose gates would
exclude the crate or every top-level item
with Cargo's feature flags alone. A file with no items can be an intentional
placeholder. A zero count doesn't establish that every program runs tests.

Each row names the package and target. A `check-test` output costs compiler
work even when no lane runs the program. A `test` output also needs a link.
Dev externs count distinct direct dependency names from dev declarations
across the affected outputs. Requests count sweep and operation pairs for
each output. When missing features vary, the summary lists their union.
Use `--details` to see the gaps for each output.

A missing feature means Cargo didn't enable it in that plan. Build scripts
and compiler flags can still set the same `cfg`. Profiling can't rule that
out, so it gives no manifest edits. Adding `required-features` can skip
working tests. Automatic selection skips a target with unmet requirements.
An explicit `--test` can fail instead. The report flags affected sweeps,
including matching globs from `tests`. In edition 2015, the default when
you omit the edition, adding the first `[[test]]` also hides other
automatically discovered tests unless you set `autotests = true`.

The other feature gates section lists targets with no such exclusion
in the profile and a positive feature term missing from the target
requirements. The unknown section lists outputs with unresolved conditions,
a custom harness or unreadable inputs. A target can appear in multiple
sections. A missing feature can rule out one variant under the scan's
assumptions while a platform condition leaves another variant unknown.

Brokkr doesn't expand macros or look inside modules. Even an ungated
import can hide a file where every test has an item gate. A check listing
tells you which tests exist for a build. Filters can select none of them.
The source scan works without recordings.

Each helper row starts at a library test target. Follow the dev edge and
then normal dependencies back to each ordinary library variant. Compare
the output counts. Separate builds can give you distinct types and
statics. A mixed edge also has another dependency kind. Removing its dev
declaration can leave the path intact.

Brokkr sorts test targets by output count and helpers by ordinary library
count. Different rows can share work. Check history doesn't measure
seconds per compiler output.

## Choosing a change

Run `brokkr profiling fanout` without a package to see the eight highest
scores. Dev-only counts compiles that depend on the change only through
the consumer's dev-dependencies. The score multiplies that count by source
commits in the last 90 days. With unknown history, the score is the
dev-only count. Zero commits give a score of zero.

The `Consumers` column counts distinct packages with dev-only exposure.
`All compiles` includes every exposed compile. Ties go by dev-only count,
then all compiles, then package name.

Give a workspace package name or a unique suffix after a hyphen. An exact
name wins. The summary shows every dev cut and up to eight other groups.
Use `--details` for all groups, direct branches and compiler outputs.

For example, compare a library change with an edit to one integration test.

```sh
brokkr profiling fanout
brokkr profiling fanout google
brokkr profiling fanout sync --target test:attachment_lifecycle
brokkr profiling fanout google --profile edit --details
```

The default assumes a change common to all compiles of the library,
including its unit tests. For a package without a library, it assumes a
change to all its programs. Use `--target KIND:NAME` for a single Cargo
target. The kinds are `lib`, `bin`, `test`, `example`, `bench` and
`build-script`. A file can belong to more than one target.

Brokkr uses the default check profile unless you name one with
`--profile NAME`. It includes the builds in `check --graph` for that
profile, even on a prose-only change. It leaves out fixture lints and
extra builds to list tests for a complete claim. Like `check --graph`,
it plans in scratch space. It leaves the workspace lockfile and stored
builds alone. Cargo can still fetch dependencies.

## Reading the report

Each compile counts a distinct compiler output. Several requests can
share it. In a package report, the first count covers the whole change.
Consumer rows divide those outputs into groups. Brokkr counts script
runs, documentation and doctest nodes separately. It can't predict
rebuilds from build script file watches or files a macro reads. A star
in the ranking marks a package with a build script.

A single cut removes the only path by dropping one dev-dependency.
A joint cut needs all the listed dev branches. A normal dependency still
supplies a path when you remove its dev declaration. The library can
also have the dependency even if its tests don't use it.

In `--details`, a vertical bar separates direct branches. Brokkr shows
one shortest path per branch in each plan. A normal path back means the
dependency itself reaches the consumer's library. Each output lists its
target, mode, platform, Cargo hash and the requests that reach it.

Counts for different changes overlap. Keep the feature selection in mind.
A dev declaration can request features that other declarations also enable.
Removing a declaration can change the resolution. Moving a test still
requires compiling it somewhere. The report estimates neither savings nor
elapsed time.

Git counts non-merge commits touching the package's `src/` in the last
90 days on the current history. It doesn't follow renames. Missing source
directories, shallow clones and unavailable history give `unknown`.

## Checking who uses a dependency

For dev cuts, read `63/64 unused` as 63 targets whose every exposed
variant reported that dependency unused. Brokkr names exceptions
and marks conflicting reports. The missing count includes targets
missing even one report.
If another group in the package lacks a report or has an exception,
brokkr qualifies an otherwise unanimous result. Use `--details` for
individual hints, including dependencies that survive a dev cut.

A compiler report that omits the dependency means `not flagged`. Without
a matching report the answer is `unknown`, including before the first
build. A helper's report says nothing about which of its own dependencies
the caller needs.

The cache can predate your edit. Macros and imports for linking can affect
the answer. Check the source and test coverage before changing a manifest.

## Refusals

Like `check --graph`, profiling skips the check's dependency inventory.
A missing crate for another platform can stop a check even when profiling
prints a report. For a selection error, check the package and target names
in the selected profile.

| Message | Cause | Fix |
| --- | --- | --- |
| `graph inspection requires an up-to-date Cargo.lock` | Cargo needs to create or update the lockfile. | Run a check first. |
| `unknown workspace package` | No member matches. | Use a workspace member name. |
| `ambiguous workspace package` | Several names match. | Give the full name. |
| `no such compiled target in this check` | The profile omits the target or the name differs. | Check the target kind and name in the selected profile. |
| `unsupported binary dependency` | Cargo may use a binary as a build input. | Choose a profile without that dependency. |
