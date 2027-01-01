# Build profiling in brokkr

Rows A to C and E are built. See `docs/commands/profiling.md` for the
shorter checks report, `fanout` and `show`.
The rest is not. It replaces what we use `buildprof` for, and adds a measure of something
`buildprof` can't show: how much a small change in one package makes the rest of the workspace rebuild.

Questions, for a person or an agent, answered as text:

1. Which dependency makes small changes expensive, and which tests pay for it without using it?
2. Why did that command take so long? What held it up?
3. Why was this compiled at all, and why twice?

The first needs no recording. One agent did the research, another reviewed this plan against the
source of cargo, rustc and brokkr, and against ten of our workspaces. Their reports are on bygg in
`.brokkr/profiling/`, which git ignores: `report.md`, `warm-check.md` and `plan-review.md`. The review has the
details that whoever builds this needs, with the places in the source.

## What we know

- A `.buildprof` file is a Perfetto trace in protobuf, compressed with zstd. It has processes, file events and, if
  asked, the compiler's own profile. It has nothing from cargo: not why a crate was compiled, nor what it waited for.
- Recording processes cost 3 to 6% on a cold nidhogg build of 9.5 s. The compiler's profile doubled the time.
- `brokkr check --graph` already plans every build of a check and compiles nothing. Its plans mark which
  dependencies are dev-dependencies.
- rustc tells cargo which dependencies a target doesn't use, for every target, and cargo keeps that with the cached
  messages. So "who really uses this" can be read for targets that were built before.
- Cargo knows why it compiles something, but an unpatched cargo only hands that over together with its HTML report or
  a log that holds environment values. See part 3.

So: build our own, no dependency on `buildprof` and no copy of its tracer. It stays useful for the rare question
about a subprocess or a file nobody expected. In straumr, `buildprof brokkr check` makes
one Linux signal test fail because it traces processes as a debugger does.

## Part 1: what a change costs

The problem, as measured in bifrost (bifrost#64): one changed error message in `google` rebuilt 398 artifacts, and
the check took 64 s against 34 to 36 s. 384 of them were targets of `sync`: 63 test files and its own unit tests, in
three resolutions, for clippy and test. One of those files uses `google`. Dev-dependencies belong to the whole
package, so all of them pay.

`brokkr profiling fanout` answers: when P changes, which targets of A are compiled again, through which dependency
that A declares itself, and how many of them use it?

```text
brokkr profiling fanout google

google   one change in its library compiles 398
  384  sync       dev-dependency   64 targets, 3 resolutions, clippy and test
                                   uses it: cross_crate_conformance
   14  google     its own library, tests and examples
```

The numbers are bifrost's, the layout is a proposal. Without a package it ranks the groups in the workspace.

### How to count

- **Only what this check would build:** the default profile, or the one that is named. `check --graph` walks all
  profiles, and adding those up would count alternatives together.
- **Follow what makes cargo rebuild,** not every edge in the plan. An integration test needs the package's program
  to run, but isn't compiled again when only the program changed.
- **Start at every compile of the changed library,** its own unit tests included.
- **Trace paths within each build first,** then count an output that several builds share once. Never match by name
  or features: different builds can look the same.
- **Say what was assumed.** The heading says "one change in its library". Editing one test file rebuilds only that.

### What not to claim

- **Exposed is not saved.** 384 targets are exposed to `google`. Moving the test to a package of its own still
  builds that test, six times, so it saves 378.
- **Several dependencies can lead to the same place.** All five dev-dependencies of `sync` expose the same 384, so
  the numbers must not be added up. Show which cut helps alone, which only together, and a path that would remain.
- **Normal and dev at once** is no gain: cutting the dev part changes nothing but features. mogwai does this on
  purpose, to keep test code out of what it ships.
- **Counts of files mislead.** piners has 88 test files in one crate and one test program.
- **Features** can change when a dependency goes. Mark where a dev-dependency turns some on.
- It is work, not wall time. Much of it runs at the same time.

### Who uses it

Next to each group: how many targets reported the dependency as unused, and the names of the others. Without a
message it says unknown, never "used". It is a lead and not proof, since a macro or an import only for linking can
count either way.

This is the most useful column for the audit tickets. The review already found with it:

- **piners:** nothing in `piners-broker` seems to use its dev-dependency on `piners-evidence`.
- **straumr:** the tests of `ws` all carry `proxy`, and two files use it. In the sweep without TLS neither is even
  enabled, and 19 targets pay. The widest is `server` on `ws`: 260 clippy targets in ten resolutions, so counting
  tests alone misses most of it.
- **broadarrow:** in `worker` only the library's own tests use `daemon`.
- **ratatoskr:** in `db-read` one test uses `db`, which itself builds on `db-read`. Small and clean.

### How often

Commits that touched the package's source in the last 90 days, from git, with the window shown. In straumr `proxy`
had 297 and the test helper for HTTP/1 had nine, so the same count means something else. Git is optional: without
history it says unknown, not zero.

### Done when

- It gives 398 and 384 for `google` in bifrost at eb43b88c, and six for editing only `attachment_lifecycle.rs`.
- A real one-line change in straumr's `proxy` and ratatoskr's `db` compiles what it said, target by target.
- Editing only a program, a dependency that is both normal and dev, and one that leads back to its own package come
  out right.

No config keys. Failing a check when a dev-dependency gets too expensive is an idea for when we know what is normal.

## Part 2: where a command's time goes

Use `brokkr profiling show [ID]` for a command and `--json` for all its
intervals. The question usually comes after the slow run. Recording is
automatic for check, clippy, test, build, run and install, with the
exceptions in `docs/commands/profiling.md`. No config key.

### Built on bygg, 2027-01-01

The history row arrives at exit. The runtime budget measures the check
handler. The accounting journal knows individual tests on another clock.
The timeline puts the lock wait, phases and activities on one clock,
including the history and accounting IDs when available. A shared result
identifies the recipient. Only the runner measures the shared work.

The CLI measures front-end calls from outside. It knows whether it
asked for a plan alone. It can't separate planning from compilation
in a build. The front end, plan, outcome and build store match facb4bea.
There is no compiler timeline.

The CLI stops collecting at 8 MiB of events. After printing the verdict
and releasing the lock it compresses once and publishes by rename.
A slow save can delay return to the shell. A failed save or hard kill
can leave a history ID without a recording. The first writer each hour
trims a bounded sample across checkouts. See the command docs for limits.

### Reading the data for E and brokkr#339

Use `group`, `lane` and `program` intervals together. Use actual starts and
ends, since report order follows the configuration. The direct parallel
scheduler supplies rank, slots and budget. Check history has observed
counts and lane tails. Other runners lack individual program intervals.
A script's stage, duration and write policy help estimate the cost of
running it in the foreground. Its background join can take less time.

Inventory gives selected tests, planned executions, listing status and
unfiltered counts where available. An empty selection alone doesn't
prove an empty program. Join executable digests across program, support,
inventory and unfiltered events. A matching program name alone doesn't
establish sharing. A different path doesn't establish independence.
Estimates from these observations still need a trial. The first overlap
simulation for straumr predicted 18.7s saved and the trial gave 9.5s.

### Second review experiments on bygg

I used release builds, a private home and a fixture with one test.
With a long package description and a 5,310-byte file limit, both
facb4bea and the revised CLI succeeded with a 5,281-byte outcome.
Neither wrote timings. Adding a bogus timings field by hand failed
both builds because the original format rejects unknown fields.

I broke a working binary and killed the CLI after the front end wrote
the failed outcome. Building a different binary recovered the attempt.
The revised CLI, facb4bea and the revised CLI again all preserved out,
incremental and fingerprint. Hiding the front end gave a failed build
without a Cargo interval.

With 16,000 synthetic files the saving command removed 256. An extra
pipe writer gave EOF immediately at process exit. I delayed return
from the recording rename by one second. The published verdict was 0
and the lock was free. Sending INT, TERM, HUP, QUIT and XFSZ on separate
runs left the exit at 0. There was no recording directory fsync to fail.
Injecting EIO into the rename left exit 0 and no warning.

### Warm check cost

For 48 pairs I alternated which release CLI ran first in the same
checkout, home and target. The fixture had one passing test. Every
check reused three artifacts and rebuilt none. External median time
including shutdown was 304.30 ms on facb4bea and 303.45 ms here.
The median paired difference was -0.17 ms (-0.06%). That does not
establish a speedup. The median paired CPU difference including
children was -1.43 ms. Peak RSS from wait4 rose by 142 KiB in the
median pair. These runs exclude the hourly sweep.

## Part 3: why something was compiled

Together with landing 3 of `build-hardening.md`, which needs the same facts from cargo.

**The way around cargo's HTML report that landing 3 describes doesn't work.** Cargo writes the report whenever its
logger has messages in memory, whatever the real config says, and on a check it then fails, since the directory for
the report was never locked. The other log goes to cargo's home directory and holds environment values. So we choose:

- **A small change to the cargo we link:** an observer that gets the events, and nothing else. It means keeping a
  patch for each new cargo, until they take it. `cargo-front/` has promised until now not to patch cargo.
- **No patch:** counts, times and "changed since", but no reasons. Landing 3 then can't say why, and brokkr's own
  check can't fail on a rebuild that nothing explains.

Proposal: the small change, and offer it to cargo. Landing 3 is worth it on its own.

- **`brokkr profiling why PACKAGE`:** the reason cargo gives, in which variants it was built, what differs between
  them, and what asked for each. Cargo names the first stale input it finds, which need not be the only one. What
  brokkr itself removed beforehand is said as such.
- It changes the format between brokkr and its front end, so landing 2 must be on a host first.

## Part 4: what held it up

Only once part 3 delivers events.

- **`brokkr profiling path [ID]`** follows what released what, back from the last thing that finished, with the
  runner-up at each step. Cargo has no event for "could have started", so gaps are shown as gaps, and not blamed on
  a crate.
- **Seconds in `fanout`,** from recorded compiles of the same kind on the same host.
- **Idle cores** need a count over all compilers, and the sidecar follows one process. Later, if we miss it.

## Part 5: what to do about it

### Built for row E

Bare `brokkr profiling` ranks estimated savings and observed waits in
seconds per check, then prints the shorter source scan. The sample is
three to five good warm checks on this host and profile, limited by
retention of the runtime samples, recordings and execution plans. The
command matches the current lane labels, kinds and build shapes. It
checks the recorded work, test identities, groups, scripts and inventory
against the latest matching run. It cannot see every change of input.

The replay uses the real allocator and admission order, with measured
test times in listing order. It keeps the time beyond the predicted
test wall at the recorded grant. Only the execution groups count.
Doctests keep their cost. Joining groups can require moving a doctest
and changing failure order. Shared test and support paths are evidence
to check, never proof of safety. The script estimate overlaps slow
foreground entries with each other and the clippy and rustdoc phases.
An existing background job can limit that gain or erase it. The report
names a script that consistently keeps the check waiting at the join.
It can't see dependencies on a cold build or predict contention.

The last program's wait starts after the other programs in the whole
group finish or at its own start, whichever comes later. It is an
observation. Brokkr gives no advice to hand-order sweeps or override its
slot grants. No reminder runs after a check.

An empty unfiltered integration listing has its own interval. The
report can price listing that program, not compiling or linking it.
`--details` gives lane walls, repetitions by program and test name,
and the longest timed tests. No recommendation to drop coverage.

The list below includes work beyond E. The compiler facts for repeated
builds and changing inputs need D. Seconds per dependency belong to F.
The cost of a benchmark hidden inside an ordinary test cannot be
identified from a test name. Cargo call time includes planning.

### Trials on bygg, 2027-01-02

Three full warm checks per configuration in private copies. Seconds
inside check, excluding the lock queue. The estimates used the three
original runs. The last straumr edit adds to the preceding one.

| Revision and change | Estimated saving | Full checks | Median tests | Median check saving |
|---|---:|---|---:|---:|
| straumr b1aa7c96 | | 86.71, 82.20, 83.93 | 48.43 | |
| Overlap 14 at 32, move doctests | 22.6 | 60.26, 59.84, 59.74 | 25.55 | 24.09 |
| Also move five scripts | 3.9 | 57.20, 57.14, 57.48 | 25.31 | 2.64 |
| bifrost eb43b88c, edit profile | | 29.49, 30.11, 28.10 | 10.64 | |
| Overlap 12 at 16 | 3.8 | 23.45, 24.02, 23.96 | 6.13 | 5.54 |

Leave `all` first in straumr. Change the six parallel entries and
eight narrow entries, keeping `bench-allocations` separate. The five
scripts were script-tests, features, workspace, autobahn-harness and
ci-required-tests. Keep writes enabled for script-tests. Foreground
script time fell by 3.86s while prepare rose by 1.05s. The changes
saved 26.73s together. The journals matched by lane, resolution,
package, target and test across each project's trials. Straumr had
9,025 tests and 661 doctests, bifrost 36,847 and 32. These trials
check coverage and timings on this host. They can't prove isolation.

Straumr fb9572c0 already had overlap and background scripts. Three
warm checks took 58.62, 58.28 and 58.34s with 9,712 passes. Brokkr
found no consistent large opportunity. It measured 7 ms to list
straumr-server::features with no tests in all.

Three further checks of the original bifrost config with listing times
gave a 3.7s overlap estimate. The unfiltered programs public_surface
and test_support_seam were empty in two lanes each. Individual listing
medians were 5 to 14 ms. Nothing here prices their builds.

The smaller controls were protohoggr 806cb58 (2.38s, no lead) and
kvakk 76d3cf9 (19.55s). In kvakk linux-reporter already ran in the
background and held up listing by 10.8s alone. Moving the foreground
scripts would just start that wait sooner.

### Original questions

Seen when straumr resolved straumr#218: 130 fewer rebuilt artifacts saved 4 s, while one test program held up every
check by 14 s, and nobody saw it. It was in `check-history --details` all along. So `brokkr profiling` without
arguments becomes a short list, ranked by **seconds per check in this project**, from the recordings:

```text
where the last 20 checks could be shorter
   14 s  test lane "all" waits for straumr-ws/async_model alone
    ...
```

What it can look for, all from what brokkr knows or will record:

- **A lane that waits for one program,** with what would help: more threads, or a test that is too long by itself.
- **Empty test programs:** built in a sweep where they have no tests. Check whether `required-features` in `Cargo.toml` is safe.
  Straumr had 47 files like that and wrote its own text rule against it. Brokkr lists the tests of every program, so it
  can say this for every project.
- **Dependencies that make changes expensive,** from `fanout`, in seconds and weighted by how often they change.
- **Work repeated for nothing:** the same thing built, documented or asked again without a reason.

Piners and mogwai went through this by hand before, and wrote down what they learned (`reference/brokkr.check.md` in
piners, `reference/performance.md` in mogwai). What they found belongs in the list too:

- **A value that changes with every commit** and is read at compile time low in the graph, such as a commit id from a
  build script, rebuilds everything above it. The list names the value's variable, never what is in it. Needs part 3.
- **What each sweep costs,** with its tests that also run in another sweep. Sweeps outside overlap groups run one after another.
  The cost of a group counts once. Running a test twice can be on purpose, so this shows the price and no advice.
- **Scripts that hold up the rest:** a `[[script_check]]` that builds nothing and takes seconds before clippy could
  say `stage = "background"`. Not when it is there to fail early and cheaply.
- **The few longest tests,** and measurements that run as tests in every check.
- **Time in tests against time in compiling.** Piners builds its tests at `opt-level` 1 because running them dominates,
  mogwai forbids that by its own rule. So brokkr shows both times and leaves it at that.

Rules:

- First ask whether brokkr can do better by itself. The test program above was split properly by the project, and
  brokkr gave it one thread. That is a fault to fix, not advice to give.
- No item without seconds that were measured. Counts alone sent us after the wrong thing.
- Not in the output of `check`, where agents would see it in each run and act on it at the wrong moment. One line there
  at most, when a check got clearly slower than it used to be.

## Left out

- Comparing two recordings. `--json` and a diff will do at first.
- The compiler's own profile, and reading `.buildprof` files. `buildprof` is there when we need it.

## Order

| | What | Needs |
|---|---|---|
| A | `fanout`: counts, groups, git | nothing |
| B | `fanout`: who uses it | A |
| C | Recording commands, `show` (built) | nothing |
| D | The change to cargo, landing 3, `why` | a decision, and landing 2 on every host that installs it |
| E | Shorter checks, overlap, scripts, program waits and empty listings (built) | C |
| F | Seconds in `fanout` and in the list | C |
| G | `path` | C and D |

## To decide

- Whether we carry a small change to cargo. Needed for D, not before.
