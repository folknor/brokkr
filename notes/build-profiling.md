# Build profiling in brokkr

Rows A to C are built. See `docs/commands/profiling.md` for `fanout` and `show`.
The rest is not. It replaces what we use `buildprof` for, and adds a measure of something
`buildprof` can't show: how much a small change in one package makes the rest of the workspace rebuild.

Questions, for a person or an agent, answered as text:

1. Which dependency makes small changes expensive, and which tests pay for it without using it?
2. Why did that command take so long? What held it up?
3. Why was this compiled at all, and why twice?

The first needs no recording and comes first. One agent did the research, another reviewed this plan against the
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

Brokkr's own record of each command, without anything new from cargo. In an unchanged bifrost check 15 of 36 s were
cargo's front end, metadata and compiler questions, and no tool showed that. Sleeps of 10 ms, over 300 of them, took
3 s. Both were found by hand.

- **Recorded:** waiting for the lock apart from the work, each phase, and inside it planning, metadata, the store,
  compiling, listing and running tests, and waiting for output. Time nobody accounts for is shown as such.
- **Each compile's time** comes from `cargo-front/src/watch.rs`, which sees every one already.
- **Never recorded:** environment values, whole command lines, secrets.
- **`brokkr profiling show [ID]`** gives the whole on one screen, `--json` the rest.
- **Every command by itself, if it costs next to nothing.** The question comes afterwards, when it is too late for a
  flag. `--profile` already means something else. Aim for 1%, measured over many alternating runs, with the absolute
  cost shown too: 1% of a small check is 14 ms. If it costs more, it gets a flag.
- **Kept** per user and project under an id made when the command starts, since a killed command has no history row.
  A recording that broke off is kept and says so. Old ones go by themselves: 14 days and 512 MB per project.
- A recording that fails never changes the result of the command.

### Built on bygg, 2027-01-01

Recording is automatic for commands that record history. No config key.
`show` reads without the lock and never becomes the most recent command.
`check-history --details` gives its ID. See `docs/commands/profiling.md`.

The history row comes at exit. Check runtime rows cover the handler,
the accounting journal has the test events but no common command clock,
the lock journal rotates and the human logs can lose their middle.
So the history row number and the accounting ID, when present, go into
a private timeline. It uses the queue's wait clock, the existing phase
and sweep timers, the scheduler and prepared inventory. It never copies
arguments, diagnostics, environments or the test streams.

For E and brokkr#339, read `group`, `lane` and `program` together.
Use actual starts and ends, not the order in which the lanes reported.
The rank, slots and budget are those of the parallel scheduler.
`inventory` distinguishes selected tests from executions and says whether
listing worked. A zero after filtering doesn't mean an empty program.
Use an unfiltered count where available. Program and support records
identify executable paths by digest. The same program name alone doesn't
establish that the executable was shared. Script records have their
stage and write policy. None of this proves that two lanes can safely overlap.

Both compatibility generations stand. No build input changed. The
optional timing file beside a request has its own versioned name.
A plain front end without that observer still builds, with less timing
detail. An older reader ignores the optional ID in the check runtime row.
The CLI imports compiler completions when the front end returns. Killing
the CLI mid-build can lose that attempt's compiler detail, with the
attempt left open. No tracer, Cargo patch or per-test event copy.

### Cost and cross-checks

Private clones of nidhogg 97ee0ca (`check -p nidhogg-devkit`), bifrost
eb43b88c and straumr b1aa7c96 (default checks). One private target per
clone. Release binaries, alternating warm pairs in both orders, with
the recording directory available or blocked by a regular file.
The latter also tests that a write failure leaves a passing check green.
Both paths still have the probes for whether to record. Times include
startup and exit on an external monotonic clock. Omit pairs with lock
contention from the cost comparison. Negative differences reflect noise.

| Check | Pairs | Median off | Median on | Median paired change | Median recording |
| --- | ---: | ---: | ---: | ---: | ---: |
| nidhogg-devkit | 40 | 1.072 s | 1.074 s | -0.57 ms (-0.05%) | 23,871 bytes |
| bifrost | 8 | 28.520 s | 28.354 s | -127 ms (-0.45%) | 568,575 bytes |
| straumr | 6 | 82.680 s | 82.751 s | +132 ms (+0.16%) | 610,899 bytes |

All 112 checks passed with zero rebuilds. Two bifrost pairs had lock
waits. No recording dropped events. The median paired CPU increases
were 3 ms, 71 ms and 538 ms respectively, at most 0.31% of CPU time.
The wall time differences were small enough to keep recording automatic.

On a separate fixture, the external and recorded times in milliseconds
were 542/540 cold, 475/473 unchanged, 185/183 with a compiler error and
3527/3525 behind a three-second lock holder. The last recorded 3016 ms
of queueing and 509 ms of work. Killing a queued check left a readable
prefix with an open wait. A marker in the environment, a command
argument and a compiler error never appeared in the records.

The straumr runs made 210 Cargo calls without a compiler call. Planning
took 8.4 s of 15.3 s in Cargo. Dependency rules alone asked for 67 plans.
The median test phase took 48 s. In http1-server, conformance runs one
test for 12 s and has the lane to itself for the last 4 s. In all,
server's suite takes 15.8 s but runs alone for only 0.34 s.
Bifrost made 146 Cargo calls without a compiler call and spent 7 s
planning. Waiting for output after exit covered 1.09 s of wall time.
A median of 200 such waits took 9 to 13 ms each, consistent with the
10 ms pipe poll interval. Waits can overlap. These timings alone
cannot establish how much time a change would save.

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
- **Empty test programs:** built in a sweep where they have no tests. The fix is `required-features` in `Cargo.toml`.
  Straumr had 47 files like that and wrote its own text rule against it. Brokkr lists the tests of every program, so it
  can say this for every project.
- **Dependencies that make changes expensive,** from `fanout`, in seconds and weighted by how often they change.
- **Work repeated for nothing:** the same thing built, documented or asked again without a reason.

Piners and mogwai went through this by hand before, and wrote down what they learned (`reference/brokkr.check.md` in
piners, `reference/performance.md` in mogwai). What they found belongs in the list too:

- **A value that changes with every commit** and is read at compile time low in the graph, such as a commit id from a
  build script, rebuilds everything above it. The list names the value's variable, never what is in it. Needs part 3.
- **What each sweep costs,** with its tests that also run in another sweep. Sweeps run one after another, so each
  adds its slowest program to the check. Running a test twice can be on purpose, so this shows the price and no advice.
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
| E | The list of part 5: waiting lanes and empty test programs first | C |
| F | Seconds in `fanout` and in the list | C |
| G | `path` | C and D |

## To decide

- Whether we carry a small change to cargo. Needed for D, not before.
