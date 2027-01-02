# brokkr check

This page covers `brokkr check` and the parts of `brokkr test` it shares: the
command, its flags and output, sweep selection, and every phase up to the
tests. The reference part starts at "Usage" and runs through one section per
phase, then "Exit codes", "Sweep log lines" and "Sweep selection".

`check` is the full validation pass. It runs these phases:

- gremlins, header, textlint, manifest and bench
- script checks, dependency rules and publish cycle
- clippy, the optional rustdoc and member-check
- prepare and the tests
- coverage, under a complete claim
- fixture-lint, when configured

`brokkr test` runs the cargo tests matching one name against the same sweep
set. The config behind both (`[[check]]`, `[[dependency_rule]]`, `[test]`,
profiles) is in `brokkr man config` and `brokkr man sweeps`.
The rest lives in sibling topics:

- `brokkr man test-lanes`: the test phase and its lanes (serial, parallel,
  process-isolated, nextest, doctests), coverage, diagnostic continuation,
  sweeps that resolve packages alone, member-check, dead filters and required
  tests
- `brokkr man conventions fixture_lint`: the fixture-lint phase
- `brokkr man test`: `brokkr test`
- `brokkr man hygiene`: time ceilings and the per-test cap, strays, the rustc
  guard

On nightly, brokkr checks local compiler inputs by content. The first build
after switching from timestamps recompiles dependencies too. Other compilers
still use timestamps, so an edit with an old modification time can leave a
test program stale. brokkr also checks documentation and build script inputs
that Cargo knows. A macro or build script can read files it never reports.

## Usage

You pass test arguments to `brokkr check` after a leading `--`. brokkr splits
them on a second literal `--`:

- Tokens before it are read as `cargo test`'s: `brokkr check -- --test cli_sort`
  scopes the run to one test crate.
- Tokens after it go to the libtest lanes. For example,
  `brokkr check -- -- --ignored` selects ignored tests on libtest lanes.
  Nextest sweeps refuse arguments after the second `--`.

For a test name, use `brokkr test -p PKG NAME`. Omit `-p PKG` if the project
has a default package. To run other phases too, use
`brokkr check -p PKG -- NAME`. Choose a name that matches in every selected
sweep. Several sweeps can test the same package.

With no second separator, every token is cargo-level. The leading `--` is
required: `check` doesn't collect trailing arguments, so an unrecognised
brokkr flag is a parse error rather than a token silently forwarded.

A Cargo positional test name also filters tests in the direct and nextest
lanes. For example, `brokkr check -- --test cli_sort parses_paths` builds
the `cli_sort` target and selects tests matching `parses_paths`.

A libtest option operand stays with its option even if it starts with a dash.
For example, `brokkr check -- -- --skip --ignored` skips names containing
`--ignored`. If you pass libtest `-Z unstable-options`, brokkr uses that
option to enable its JSON event stream. See
[Process isolation](check.test-lanes.md#process-isolation) for how the
isolated lane applies name filters.

The test phase fails when a lane ran zero tests because no test binary was
built or its filters excluded everything, so a too-narrow profile and filter
combination can't green-light a check. On the serial and nextest lanes a unit
that legitimately ran zero tests, with nothing filtered out, still passes. An
all-doctest crate is one, since doctests are left out by default, and so is a
crate whose every test is `#[ignore]`d. The parallel and process-isolated
lanes refuse a selection with nothing to run. The test line names such a unit
as `no tests ran in SWEEP` rather than folding it into the total. On an
explicit `-p PKG` spot-check, brokkr also warns when the unit ran no tests and
reported no ignored tests. The warning names the sweep and package. Only a
hand-typed `-p` gets that warning.

## Lock wait

`check` and `test`, like every locked brokkr command, wait for the global
per-user lock instead of failing. If another brokkr command holds it (a bench
run, say), the command prints `[lock] waiting for the brokkr lock ...` and
proceeds once the lock is released. It never fails with
`lock: already locked`, so you have no lock error to handle.

The wait is serialization, not machine congestion: the lock exists so brokkr
commands never overlap. The line `[lock] acquired - you now hold the global
brokkr lock for the duration of this command` marks the point after which
this command has the lock to itself. The wait has no effect on any timing or
result measured after it. We keep both lines' wording fixed on purpose: every
terser revision was misread by agents as other brokkr commands contending for
the machine.

`brokkr lock` shows who holds the lock and what it's doing. brokkr asks the
holder itself over its control socket, so this works across sandboxes. When
the holder recorded the same `CODEX_THREAD_ID` as the waiting command, the
wait says so: the holder is almost certainly the agent's own earlier command,
still running in another exec session. Wait for it or confirm that you own
that session before stopping it. Other agents can have commands queued in
the same project.

### Failing before the wait

Before checking the lock, brokkr refuses arguments after a second `--` if
the command and config unambiguously select a nextest sweep. This planning
error has no run log or `--json` trailer. If a package spec or glob needs
the workspace roster, brokkr checks the selection under the lock.

When `check` would have to wait, it first runs the phases that only read, for
at most 10s:

- gremlins, header, textlint and manifest
- the `pre-clippy` script checks that don't need the lock, in order, up to the
  first that can write (`brokkr man conventions script_check-needs_lock`)
- dependency rules that name no sweep, and publish cycle, if no `pre-clippy`
  or `background` script check can write

The first failure ends the command: it exits 1 without queueing, and the
`--json` trailer names the phase. brokkr changes nothing in this pass. It says
`stopped before queueing for the lock`, and no run log is written.

Once it has the lock, brokkr plans the check again and runs any repairs.
It uses the config it loaded at startup. For gremlins, header, textlint and
manifest it compares the Git file list and reads each scan's inputs again.
If they match, brokkr can use that scan's counts and warnings. Otherwise it
runs the scan again. Scripts and dependency checks always run again if the
plan calls for them.

The recording shows the early work under `Checking files before the lock`.
Phase times cover the work under the lock, including the comparison.

The early phases leave the verdict to the locked run in these cases:

- A file needs a gremlin repair. The repair waits for the lock, so brokkr names
  the file and judges nothing.
- brokkr's own edits of a toolchain pin or a Cargo config stand in the checkout,
  usually because the command holding the lock works there too. The same goes
  for a pin that Git lists but that isn't there.
- A file changed while brokkr read the tree, or Git lists files under
  `.brokkr/`.
- A `background` script check can write, or brokkr would edit the toolchain
  pin or the Cargo config first. No script check runs early.
- A phase can't finish, or the 10s pass. A phase that has to ask Cargo can't
  finish where brokkr would edit the toolchain pin or the Cargo config first.

A `--textlint` or `--script` run can finish here, with a pass as well as a
failure (see "Selected entries"). It says `judged without waiting for the lock`.
An `--audit` never needs the lock.

### Waiting beneath a brokkr

A command doesn't wait for its own ancestor. A brokkr started beneath a locked
brokkr refuses at once instead (see `brokkr man hygiene descendant`).

## Flags

`check` takes these flags:

- **`-p`, `--package PKG`** (repeatable): compile and test only the named
  packages of every sweep (clippy, rustdoc, test, member-check). See
  "Package scope" below. A `certifies = "complete"` profile rejects it.
- **`--group`, `--alone`**: check the `-p` packages by themselves, in place of
  the configured sweeps. See "Package scope". They conflict with each other,
  `--profile` and `--gate`.
- **`--features`, `--no-default-features`**: run one ad-hoc sweep with no
  `build_packages`. These override sweep selection only; the resolved
  profile's run shaping (skips, filters, thread policy) still applies. See
  "Sweep selection".
- **`--profile NAME`**: select a `[test.profiles]` entry. Conflicts with
  `--features` and `--no-default-features`.
- **`--gate`**: run the profile `[test] gate_profile` names, which brokkr
  checks at load to certify `complete`. This is the stable pre-commit
  invocation. Conflicts with `--profile`, `--features`,
  `--no-default-features` and `-p`. Any `complete` claim rejects trailing
  `-- ...` test args (see "Exit codes").
- **`--json`**: append one machine-readable summary object as the last line
  of stdout. Human output, warnings included, stays on stdout, except the
  `[dir]` line that `-C` adds and startup warnings. See "JSON summary".
- **`--commands`**: print every sweep's full cargo command instead of the
  collapsed shape line, and a failing sweep's command beside its diagnostics.
  Without the flag a failing sweep's command goes to the run log (see "Sweep
  log lines").
- **`--timings`**: after the check, print every test that ran, slowest
  first, by wall-clock time with build time excluded.
- **`--audit`**: explain the run without running it (see "Audit").
- **`--graph`**: print what a check builds and runs, and stop (see "Graph").
- **`--textlint NAME`, `--script NAME`**: run only the named entries (see
  "Selected entries").
- **`--force-rust`**: waive the markdown-only shortcut (see "Markdown-only
  shortcut").

## Package scope

`-p` picks which packages of a sweep are compiled and tested, in place of the
sweep's own selection. It doesn't change what the sweep resolves together, so
each package keeps the features it has in the whole sweep (`brokkr man sweeps
resolve`). A narrowed run therefore builds the same crates as the full one,
and the two reuse each other's work.

To ask what packages prove by themselves, add `--group` or `--alone`:

```sh
brokkr check --group -p app -p core   # these two together, nobody's help
brokkr check --alone -p app -p core   # each by itself
```

Either runs one sweep of exactly those packages, named `group` or `alone`, in
place of the configured ones. It has the features you give with `--features`
or `--no-default-features`, and is otherwise an ad-hoc run (see "Ad-hoc runs").
You can alternate `--alone -p a` and `--alone -p b` without losing either
build. See `brokkr man config build_budget` for when ad hoc builds expire.

Per sweep, brokkr intersects the set with the sweep's scope. A package that
the sweep's `packages` list, or (in the test phase only) its
`test_exclude_packages`, rules out is dropped. A sweep that keeps none is
excluded from that phase, as `brokkr test` reports SKIP. So `-p a -p b` still
reaches `a` in the sweep that admits it when `b` lives in another sweep. An
excluded sweep builds nothing for that phase, its `build_packages` support
binaries included. If every applicable sweep is excluded, the phase fails
rather than reading as green (see "Invocation selection" for when).

`-p` takes a package name, a package ID spec or a glob, as cargo's does (see
`brokkr man sweeps check-package-operands`). brokkr compares the workspace
members the two sides select, not how they are spelled. So `-p foo` reaches a
sweep that lists `foo@1.2.3` or `fo*`.

In the test phase, brokkr also skips each `doc_only` resolution that your
`-p` leaves without a library to test (see `brokkr man test-lanes doctests`).
When a sweep admits only some of the members your glob selects, it runs with
those. A `resolve = "alone"` sweep gets one build per member.

The `invocation:` line up front shows `-p PKG ...`. When the sweeps' package
rules narrow the selection, one `package rules narrow this selection`
announcement follows the phase announcements. It groups the sweeps by what
each phase made of them:

```text
  vm, runner: excluded (not admitted - -p x is not in this sweep's packages list)
```

When the phases differ, it names them apart (`clippy: eligible | test:
eligible with -p b (not admitted - ...)`). Per phase it reports the
admission (the dropped packages) and the disposition: eligible, excluded,
deduped (and onto which sweep), or not applicable. A phase the run skips is
left out. Eligible means planned, never "will run": an earlier failure or a
stop can still end the run first.

The per-phase `skipped`, `dropped` and `deduped` lines go to the run log only.
`brokkr clippy`, which has no announcement, still prints them. The `--json`
summary has a `package` field, comma-joined for a multi-package run.

## Output

A passing run prints one line per phase, not per sweep. An LLM runs `check`
many times a session and pays for every green line on every run, so a green
run prints only what can change what you do next. A five-sweep run reads:

```text
[run]     gremlins, textlint (94 rules, 1043 files), manifest, script-check (14 checks), dependency rules (21 rules, 17 checked workspace packages), publish cycle: ok in 0.6s
[run]     clippy: ok (5 sweeps) in 1m12s
[run]     rustdoc: ok (4 sweeps) in 58.0s
[run]     script-check: ok (2 checks)
[warn]    cargo test: 0 errors, 1 warning
[warn]      warning broadarrow-ba v0.1.0 (...) ignoring invalid dependency `broadarrow-ba` which is missing a lib target
[warn]      (sweeps: threaded/telemetry-features, doc-twin/doctests)
[run]     test: 6546 passed (5 sweeps; slowest parallel binary broadarrow-daemon/broadarrow_daemon 32.8s in threaded/default) in 4m35s
[result]  check passed in 7m01s (profile standard, 5 sweeps; lints allowed: rustdoc::private_intra_doc_links)
```

The convention phases, gremlins through publish cycle, share one line with
their counts. Each build phase prints one line with its wall time as it
completes:

- clippy, rustdoc and member-check
- prepare, on a complete profile (any other run logs it)
- test, which closes with `test: N passed (S sweeps; ...)`, adding
  `, M ignored` and `, K filtered out` when non-zero, so a green run always
  says how much it ran
- coverage, which adds the accounting line
- fixture-lint

brokkr streams these per phase rather than rendering them at the end, so a run
the watchdog kills still shows which phases finished. A pre-test or post-test
script-check stage keeps its own line.

A green run moves the rest to the run log; "Run log" says what the log
retains. That covers:

- each sweep's shape and cargo argv
- per-sweep counts and parallel allocation and fan-out times
- the parallel plan, and the process-isolated and nextest lanes' line per
  passing test
- config-derived skips and build-shape dedupes
- the feature-token drops of a narrowed run

### What prints on green

Some lines print on a green run because each changes what the verdict means:

- An `invocation:` line up front naming what this run changed about the
  configured gate: `-p`, a bounded preview of forwarded `-- ...` args, and
  `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` inherited from the environment.
  A set-but-empty variable counts, since cargo reads an empty one as a live
  source that shadows the config-file rustflags.
- The ad-hoc features, `skip_phases` and markdown-only announcements.
- `-p` drops and skips per sweep.
- Warnings (see "Warnings").
- Zero-test units on the test line.
- The verdict line's context: the profile, the sweeps that ran, and a bounded
  summary of `[lints]` suppressions (six names per group, with an omitted
  count for longer lists).

The suppressions sit on the verdict rather than a phase line because they
narrow several phases alike: clippy (`-A`), rustdoc (dropped at ingestion)
and every compiling phase (test, coverage, member-check, through rustflags).
Fixture-lint is the exception; it takes no allows. `allow_exact` lists its
lint names only; its scope is fixed and stated under "clippy allow_exact".

`cargo::` lints are listed in a separate `(sited)` group, because brokkr never
passes them to a build. A script that builds its own `-A` list from `[lints]`
has to skip them too, or rustc fails every crate with E0602. The verdict
prints on a red run too, with its context.

### Warnings

brokkr prints each warning once. It parses compiler and manifest warnings from
a passing test sweep's build, on every lane, or a support pre-build, filters
them by owner, deduplicates them by typed fields and sorts them. It holds identical rendered
blocks until the phase ends and prints each once with the sweeps that
produced it (`every sweep` when it's all of them).

Two more warnings fire on otherwise green runs:

- A parallel plan in which two or more binaries each claimed the whole
  in-flight budget (budget above 1) warns, since those binaries couldn't
  overlap.
- A `[lints]` injection whose sink brokkr chose on a guess (a
  `target.*.rustflags` selector it can't evaluate) warns that the allows may
  be inert.

Three more are advice. brokkr can see that something looks wasteful, but the
config can have a reason it doesn't know, so none of them fails a check. A
narrowed check (`-p`, `--features` or cargo arguments) skips them:

- **Overlapping builds**. A sweep resolves as a `group` or `alone`, or sets
  `no_default_features`, and its all-targets check uses only units that a
  workspace `[[check]]` with no test filters checks too. This compares
  builds. The sweeps can still run different tests. If a feature must stay
  out, name it in `without`. brokkr skips sweeps with `requires`, `without`,
  `env`, a test selection of their own or a dependency rule naming them.
- **Many large test executables**: a package's test executables, 10 or more,
  take at least 5 GB and half of what the checkout has built. Cargo links each
  file in `tests/` into a program of its own. Modules of one test target are
  linked once.
- **More executables than tests**: the test executables that only this sweep
  needs take over 1 GB, and there are more of them than tests it runs. Its
  `tests` and `lib_tests` keys choose which ones brokkr builds. brokkr skips
  this comparison if it couldn't list the sweep's tests.

brokkr gives the last two when they are new, and again when the size has grown
by half. With test profiles, only a profile that declares
`certifies = "complete"` gets those two warnings. `brokkr env` always shows
the one about a package.

### Failures

A failed check closes with what failed, by name, after everything else. These
are the last lines, before a `--json` trailer:

```text
[error]   failed: clippy in minimal
[error]   failed: test in all, 2 tests
[error]     straumr-proxy [test suite]::logins::digest_on_forwarded_requests
[error]     straumr-time [lib straumr_time]::tests::waits (timed out)
```

A sweep that runs once per package has the package after its name. A test that
was stopped because something else failed isn't listed. A run that a time
ceiling ended names the phase of the ceiling on a line of its own. The list has
no cap. The whole message of every failed test prints just above it (see
`brokkr man test-lanes test-failing-tests`).

A failure also prints what the green run left out. Each failing sweep prints
its shape (`test threaded/default: default selection, parallel`) beside its
diagnostics. On the screen a list of more than three packages, features or
filters is a count. The full command goes to the run log. The shape's package
part describes the package flags for this run:

- `-p SPEC` for a single entry or once per entry in an override
- `N package entries` for a sweep with two or more entries in `packages`
- `workspace -N package entries` for `test_exclude_packages`
- `default selection` when no package flag is passed: cargo's default
  members, which is not a claim about the whole workspace

The sweep and coverage lines count the members the entries select, so a glob
that matches five counts as five.

Every failure site has its own context. The diagnostic phases report after
all their sweeps ran, and a parallel lane after its join, so no ambient
"current sweep" could say which one a failure belongs to. An error from a
grouped clippy or rustdoc invocation names its sweep and, under
`resolve = "alone"`, its package.

A failure whose site printed its own findings (gremlins, lint diagnostics,
the test failure list, a coverage worksheet) ends in `check failed in ...`
alone. Any other error prints its message on the line above the verdict, so a
red run always names its cause. Such errors include an IO error, a
`cargo metadata` failure, a config refusal found at phase time and a spawn
failure.

### Interrupts

A graceful `brokkr kill` or Ctrl-C ends a run as `check interrupted in ...`
and exits 130, not 1, like every other locked command. No clean follows, so a
hung-test snapshot the run captured stays. For the whole run, `check` kills
the registered test groups as soon as the signal arrives, every runner that
polls the stop flag returns, and no new test group is spawned.

An interrupt before the check has the lock, in the early phases or the wait,
ends it with exit 130 and no trailer. The check has judged nothing by then.

After a later graceful interrupt, `--json` still emits its trailer, with verdict
`"failed"`.

A second signal while brokkr is still honouring the first takes the default
action and kills brokkr at once, so a wait that doesn't poll can't swallow the
interrupt and a stuck cleanup stays escapable. That exit can cut cleanup short
and skips the `--json` trailer. It's deliberate: brokkr can't tell a stalled
wait from cleanup in progress, and what an interrupted cleanup leaves behind,
later runs and `brokkr clean` reclaim. `brokkr test` and `brokkr clippy`
behave the same way.

### Run log

Each run tries to write `.brokkr/check-logs/check-MS.log` under the config
dir. Other kinds write `test-`, `crit-` and `script-bench-` logs beside it.
Commands without a dedicated log kind share the `measure-` prefix and its
retention budget. When brokkr opens a log, it keeps that log and up to nine
older regular logs of its kind. The older logs share a 256 MiB budget.
Legacy `bench-` logs stay outside retention.

The live log caps at 64 MiB. When output exceeds that, brokkr marks the
omission in the file and keeps the opening context, the start of the first
explicit error, and recent output. For a single oversized event, it keeps
the beginning and end. Console and JSON output are unaffected.

brokkr reserves one log before taking the lock. The first fresh hold that
receives the reservation opens the log before the compile-lease drain and
toolchain narration. Waiting commands can't open or prune logs. An open
failure warns and keeps history. Names advance past the newest visible
same-kind stamp even after a clock rollback.
Before the Unix epoch, brokkr advances the visible sequence or starts at 1
when it sees no same-kind logs. If the next name exceeds the filesystem's
length limit, the open fails and the command continues without a log. If brokkr can't list the whole
directory, it warns and prunes using the entries it could read. Unseen logs
can leave a kind above its retention limit. brokkr also warns when it can't
size a log or remove a log it selected for pruning.

Within that cap, the log keeps every line printed after it opened, plus the
narration a green run doesn't print:

- shapes and full cargo argv
- the `phase NAME: started` line of every phase, followed by
  `phase NAME: not configured` when the phase had nothing to run, so an inert
  phase never reads as one that checked something
- each distinct `[lints]` destination used by a reached test lane
- per-unit counts and parallel allocation and fan-out times
- the parallel plan and each sweep's slowest binary
- the reason for estimated test costs when the timing history can't be read,
  and any failure to record new timings
- the sweep, filters and reason when a partial check can't judge liveness
- why a partial `check` or a `test` continued without an execution record
- the process-isolated and nextest lanes' line per passing test

brokkr writes each event to the file as it happens, so a watchdog-killed or
panicked run keeps what it wrote up to the point it stopped. At the cap,
brokkr compacts the file in place; an exit during that rewrite can leave a
partial or duplicated region after an omission marker. The watchdog's own
kill lines go in too, best effort: they are written on worker threads, so a
write still blocked when the backstop exits the process is lost (see
`brokkr man hygiene`). Use the logs to compare runs across hosts or
investigate a slow build.

### Status line

On a terminal, one transient status line under the output names what is
running: the phase, the sweep, the process-isolated test in flight. brokkr
clears it from under every persistent line and at exit, and never draws it
when stdout is a pipe or a file, so captured output doesn't change.
Each redraw fits the tag and message into at most 100 display cells, leaving
the last column free. Control characters print as `?`. If the terminal
doesn't report its width, brokkr assumes 80 columns. With only one column it
skips the status line.

### Diagnostic lines

Each diagnostic becomes one line, with compilation noise stripped and passing
tests aggregated. There is no unfiltered mode: these renderers don't use
rustc's rendered form (source excerpt, carets, `help:` spans). brokkr reports
a Cargo record it can't decode as an error naming its stdout line number and
the parser's reason, without echoing the line, so a failure is never silent
even for a deeply nested macro backtrace.

brokkr replaces line breaks in the diagnostic with spaces. When a macro
expands outside the workspace, clippy and rustdoc show the nearest call in
the workspace if the expansion chain names one. Otherwise they show the
primary span. brokkr lists distinct displayed calls separately even when
they share a primary span.

A failed nextest pre-build prints the rendered compiler errors instead, with
their notes and help, and omits that build's warning-level messages. The
one-line form keeps a thirty-error run readable; a gate that turns into a
scroll gets read as one. A nextest sweep's failure and timeout lines name the
package, binary target and test.

### Diagnostic order

Every diagnostic phase (gremlins, header, textlint, manifest, dependency
rules, clippy, rustdoc) chooses what to show by three rules:

1. **Everything is an error**, whatever level the tool reported, except a
   warning from a dependency: a package outside the workspace, told apart by
   the `package_id` cargo attaches to each message. A dependency's warning
   neither fails the phase nor prints; a dependency's error still fails.
2. **Errors in files with unstaged changes come first**, then every other
   error. Unstaged means the working tree against the index (`git diff`) plus
   untracked, non-ignored files; staged and committed changes don't count.
   The error in the file you're editing is the one to fix first. Clippy and
   rustdoc diagnostics are sorted by lint code, file and line within each
   group, so every hit of a rule clumps together.
3. **Nothing is capped.** Every error prints every time, and no flag changes
   that. A cap plus an escape hatch would make the default view of a bad run
   a lie you have to know to re-ask about.

## JSON summary

`--json` appends one summary object as the last line of stdout, leaving the
human output, warnings included, untouched. Read the final line for the
object. This is the result contract. Its fields:

- **`schema`**: currently 2.
- **`certifies`**: the resolved profile's claim, `null` for unclaimed
  profiles.
- **`verdict`**: `"passed"`, `"complete"`, `"partial"`, `"incomplete"` or
  `"failed"`.
- **`profile`**: the profile that drove sweep selection, `null` for ad-hoc
  and legacy runs.
- **`sweeps`**: the labels of the sweeps clippy, rustdoc or the test phase
  started work on (see "Invocation selection").
- **`package`**: the CLI `-p` scope, comma-joined for several packages,
  `null` when the run wasn't scoped.
- **`failed_phase`**: `null` when no phase is attributed, including on
  success and whole-run deadlines. Otherwise one of `gremlins`, `header`,
  `textlint`, `manifest`, `bench`, `script_check`, `dependency_rules`,
  `publish_cycle`, `clippy`, `rustdoc`, `prepare`, `test`, `coverage`,
  `member_check` or `fixture_lint`.
- **`scope`**: `"prose_only"` when the markdown-only shortcut skipped the
  build phases, `null` on a full run. Without it a shortened `passed` reads as
  a full one.
- **`termination`**: how the run stopped, when something stopped it, as
  `{kind, scope}` (see `brokkr man test-lanes coverage-summary-objects`).
- **`policy_coverage`, `execution_accounting`, `doctests`**: set on complete
  profiles whose `prepare` phase ran, `null` otherwise (see
  `brokkr man test-lanes coverage`).
- **`diagnostic_continuation`**: set on a failed run, any profile, that left
  executions unresolved (see `brokkr man test-lanes diagnostic-continuation`).
- **`runtime_budget_failed`** is `true` when an enforced runtime budget fails
  an otherwise successful check. The field is absent on other runs.
- **`scripts_not_run`**: the script checks the kernel kept brokkr from running,
  each with its `name`, `stage` and `reasons`. Present on every verdict.
- **`scripts_under_fallback`**: the script checks that ran under the fallback
  restriction, each with its `name`, `stage` and `passed`.
- **`elapsed_ms`**: the run's wall time.
- **`failures`**: what failed, as the closing list names it. Each entry has its
  `phase`, `sweep`, `resolution` (the package of a per-package sweep, or null),
  `test` (null for a sweep that failed without a failed test) and `how`
  (`"failed"` or `"timed_out"`). It's empty when no sweep failed. It is the
  last field, so the end of a cut-off line still has the names.

The object is versioned and additive within a version. Fields are only ever
added, consumers must tolerate unknown fields, and a bump is reserved for
renames or semantic changes. Schema 2 was such a change: it replaced schema
1's `coverage` object, whose `run` count meant "a lane the test phase reached
listed it", with the separate policy and execution objects.

A config error before the phases run (a bad profile name, conflicting flags, a
certifies violation) emits no summary: resolve-time errors aren't run
verdicts.

## Runtime budget

brokkr measures check wall time from planning through the phase verdict.
The measurement excludes the lock wait and writing runtime history. Every
check is recorded, but brokkr judges the time only in a project whose
`brokkr.toml` has a `[test.check_runtime]` table. See
[check_runtime](../brokkr.toml.sweeps.md#check_runtime) for the keys.

The baseline is the last five good runs of the same profile and hostname. A
good run is a full, warm check that passed its phases on a clean checkout.
Runs over the limit count too, so the baseline follows the suite. brokkr
starts comparing once three good runs exist, and a check of uncommitted
changes is compared as well. What it compares depends on the work done:

- **The same work**: if at least three of those runs had the same sweeps,
  scripts and tests, brokkr compares wall time with their middle value.
- **Different work**: brokkr compares the tests this run shares with the
  baseline, summed, and the phases outside the tests whose sweeps and scripts
  are the same. Added tests and sweeps count as growth, never as a slowdown.

The limit is the baseline plus 15 percent or 3s, whichever is larger.
`tolerance_percent` replaces the 15 percent. It also drops the 3s minimum
when wall time is compared.

An overrun prints one line. A comparison without `tolerance_percent` warns
only when the previous full warm check was over as well, since one slow run
can be a loaded host. An enforced limit fails at the first overrun and exits
1 after the phases pass. A slowdown that arrives in small steps moves the
baseline with it, so set `max_seconds` to cap the total.

Cargo artifact records distinguish three cache classes. brokkr counts each
set of artifact paths once. Rebuilding a unit anywhere in the check counts
that unit as rebuilt.

- **Warm** if every observed unit was fresh.
- **Cold** if every observed unit rebuilt.
- **Rebuild** if some units were fresh and some rebuilt.

Only warm runs are compared with a baseline, because the time a rebuild takes
depends on how much it rebuilt. Runs without freshness evidence show
`unknown`. Cargo commands run by project scripts can contribute phase wall
time. Freshness comes from Cargo output brokkr captures for its own builds.

An unscoped `--gate` and `--profile` run qualify for the budget, as does a
full unprofiled check. Prose-only, partial, scoped, repair and selected-entry
runs appear in history. An `--audit` invocation only plans and leaves no
runtime row, and neither does a textlint selection that finished without the
lock.

### Runtime history

Run `brokkr check-history` to see the latest 30 checks per hostname in
recorded order, oldest first. Use `--host NAME` to select a hostname,
`-n COUNT` to change the count per host, and `--details` to show phase and
sweep wall times, test and binary counts and parallel lane tails. For a run
over its limit, `--details` also shows the phases, sweeps, scripts and timed
tests that grew most since the last good run. The walls of concurrent jobs
can overlap. For lanes sharing a budget through `parallel.overlap`, the
lane wall runs from its first admission to its last completion. It excludes
snapshot checks, allocation and waiting for other lanes to report. The
last binary runs alone within its lane while other lanes can use free slots.
Cargo rebuild timing covers the whole build
invocation when it rebuilt any unit. The parallel log times history lookup
and slot allocation separately from fan-out. Look for advance builds in
the prepare phase and any later rebuilds in the test phase.

For parallel lanes, look for the last binary, how long it ran alone, and how
many slots it claimed. Comparing its claim with the lane budget and available
cores shows capacity the lane left unused. Those counts describe the
scheduler, since other processes can use the cores during the tail. If a lane
replaces its plan, history shows an unknown expected count and counts
observations from the replacement.

Use the accounting run ID in the detailed output to find the plan and
journal within accounting retention. When the row includes a
`brokkr profiling show` command, run it in the same checkout for lock
waits and the activities within phases. The recording can expire before
the runtime row or be missing if the command died or the save failed.
Run `brokkr profiling` to look for shorter checks across repeated warm
runs, including checks with uncommitted changes. See `brokkr man profiling`.

The query reads `.brokkr/check-runtime.db` under the config directory. Each
row shows the code checkout's starting HEAD and whether brokkr could
associate the run with a clean checkout. A row marked `first observed
regression` is the first over-budget clean observation after an in-budget
clean observation of that profile and cache class. Use their commits as
endpoints for investigation. Changes between recorded commits remain
unobserved.

## Invocation selection

brokkr decides before any phase runs which sweeps each phase attempts and with
which packages. Script checks that edit the workspace make it decide again
(see "Scripts that edit manifests"). Per phase a sweep is one of:

- **eligible**
- **excluded**: the `-p` set leaves no packages in scope or no `doc_only`
  resolution with a library to test
- **deduped** onto an earlier sweep that compiles the same thing (clippy and
  rustdoc only; `check`'s test lanes never dedupe)
- **not applicable**: rustdoc on a `doc_only` carrier, and clippy and rustdoc
  on a doctest carrier a complete claim derived
- **disabled**: the phase doesn't run

A sweep that isn't eligible builds nothing for that phase, its
`build_packages` included.

A `certifies = "complete"` run first adds the doctest carriers its tested
builds are owed: one `ENTRY (doctests)` lane per build that no `doc_only`
entry carries, named at the top of the run (see `brokkr man sweeps
doctests`).

The `[[lint_sweep]]` entries the run's claim owes are lanes of clippy and
rustdoc only, after the tested sweeps. Those two phases select, narrow and
dedupe them like any sweep; the test phase, `prepare` and the coverage audit
never see them (see `[[lint_sweep]]` in `brokkr man sweeps`). An ad-hoc
`--features` run takes none.

When `-p` excludes every applicable sweep of an enabled phase, that phase
refuses as a failed run instead of reading green. The test phase refuses
before `prepare`, so a run that will test nothing compiles nothing for it.
The `--json` trailer's `sweeps` lists the sweeps some phase started work on.

### Scripts that edit manifests

A `[[script_check]]` can change what the workspace asks of the run: add a
member, change the default members, or turn a library's doctests on. What
brokkr does depends on the script's `stage`:

- **`pre-clippy`**: brokkr plans every lane again once the convention phases
  have passed, before clippy builds anything.
- **`pre-test`**: brokkr plans the test lanes again before it builds them. A
  doctest carrier the edit calls for runs in this same run. Clippy and rustdoc
  are done by then and never see the edit, so a script whose edits they should
  check belongs at `pre-clippy`.
- **`post-test`**: the tests have run, and nothing is planned again.
- **`background`**: a background command must not write what the build reads
  (see `brokkr man conventions script_check-stage`).

If the new plan differs, the run says that the workspace changed, then prints
what planning has to say about the new lanes. brokkr reads `brokkr.toml` once,
so a script's edit to it applies to the next run.

A `certifies = "complete"` run also reads the workspace again after the test
builds, before it lists any test, whether or not a script ran. If the test
lanes the workspace now asks for aren't the ones it built, the run refuses in
`prepare`. A build script, a background script or another process can cause
that. An edit made later than this check isn't seen.

| Refusal | Cause | Fix |
| --- | --- | --- |
| `the workspace changed during this run, and the test lanes it now asks for are not the ones this run built` | Something edited a manifest or a Cargo config while the run was building. The message names the lanes that were added, gone or changed | Rerun `brokkr check`. If a script makes the edit, give it `stage = "pre-clippy"` or `"pre-test"` |

## Feature projection

A `[[check]]` entry's `features` belong to what the entry resolves together.
Under `resolve = "workspace"` and `"group"` every build of the sweep gets the
whole list, whatever `-p` selects.

A package that resolves by itself is different. An `"alone"` entry over `vm`,
`strategy` and `harness` may list `vm/opcode-counts` and `strategy/hotpath`, but
cargo rejects a token the one package doesn't route ("the package does not
contain these features"). So brokkr projects the entry's tokens onto the
package in these builds:

- each package of a `resolve = "alone"` sweep, with or without `-p`
- a `build_packages` pre-build of such a sweep, or of a package that isn't in a
  group's `packages`

For a token and the build's packages P:

- A bare `f` is routed by a package that has a feature `f`, or an optional
  dependency (any kind, any target) named `f`, its implicit feature.
- `x/f` or `x?/f` is routed by a package that declares a dependency (any
  kind, any target) named `x`, or by the package `x` itself when it has `f` by
  the bare rule. The dependency name is the `rename` when there is one, else
  the manifest spelling, hyphens kept.
- Anything else (`dep:x`, more than one `/`, an empty half) is malformed and
  routes nowhere.

A token some package in P routes is kept. A token no package in P routes, but
some member of the entry's domain does, is dropped. A token nothing in the
domain routes is kept, so cargo rejects it with its own message, as the full
run does. Malformed tokens are always kept.

The domain is the entry's own selection for the phase, resolved to workspace
members before any `-p` or per-package split. A support build's domain adds
every `build_packages` entry.
`--all-features` and `--no-default-features` are flags, not tokens, and pass
through unchanged. When every token is dropped, brokkr omits `--features`.

A package that depends on the others keeps their qualified tokens. In the
example, `harness` (depending on `vm` and `strategy`) keeps both tokens, and so
does `strategy` (depending on `vm`), but neither would keep a `runner/...`
token.

brokkr states every drop once per lane, before any phase runs, in the run log
and in `check --audit`'s plan, not on the console. `brokkr test` logs them the
same way:

```text
sweep piners, -p piners-strategy: dropped piners-runner/trace (applies to piners-runner, piners-harness only)
sweep bin, build piners-runner: dropped piners-strategy/hotpath (applies to piners-strategy only)
```

The sweep's shape line, a failing command and the parallel lane's repro line
all render the projected features, not the configured list.

brokkr doesn't project features the invocation names itself: `check
--features`, `--no-default-features` and `brokkr clippy`'s ad-hoc flags. You
asked cargo for exactly those, and a token cargo rejects is yours to see.
`brokkr clippy --sweep NAME` replays an entry, so it projects that entry's
features like any gate sweep's.

The routing reads one `cargo metadata --no-deps` per invocation (each
member's `features` and declared dependencies), fetched without feature flags
and cached. brokkr reads it only when a build with tokens resolves by itself.

A lane's own builds project against the entry's selection only. A token
that only a `build_packages` package routes is kept there, and cargo rejects
it. Put support-only features on a sweep whose selection includes that
package.

## Selected entries

`brokkr check --textlint NAME` and `brokkr check --script NAME` run only the
named `[[textlint]]` rules and `[[script_check]]` entries, skipping every
other phase. Both are repeatable or comma-separated, and they combine. A
named script check runs whatever its `stage`, since stages only place checks
around phases this run skips. It also runs whatever its `when`: naming an
entry is an explicit request, so a `gate` or `off` entry runs too.

This is for iterating on one failing gate, where a full run would re-run
clippy before reaching it each time. It is never a gate:

- It prints `selected entries only - not a gate` up front.
- Clap refuses it beside `--gate`, `--profile`, `-p`, `--features`,
  `--no-default-features`, `--force-rust`, `--json`, `--timings`,
  `--commands` and forwarded test args. `--json` is refused because its
  trailer is a verdict a machine could read as a pass.
- It repairs no gremlins, since it runs no gremlins phase. A `--textlint` rule
  that matches a file whose repair was interrupted therefore fails as
  incomplete. A script can read any file, so brokkr refuses to start scripts
  if the recovery store is unreadable or a saved path in this project still
  holds a partial repair. The next full check that repairs the file recovers
  it.
- A name that matches no entry is an error listing the known names, so a typo
  can't print a green run. It fails before the lock wait.
- A failing selection exits 1 with no closing `[error]` echo of the phases'
  own reports, which printed in full. An error that isn't a phase report,
  such as an IO error from the scan, is its only diagnostic and prints.

When the lock is taken, the run gets up to 10s to finish without it, under the
rules in "Failing before the wait". Its answer is final either way, since it
only says whether the entries match the files on disk. It writes no run log and
no `check-history` row.

If the run can't finish there, it says why, reports nothing it found and waits
for the lock. That happens at once when one of the named script checks needs
the lock (`brokkr man conventions script_check-needs_lock`), and at the end
when a file that Git lists changed while a script check ran.

It selects what runs for you, never what runs for a gate. That's also why no
per-entry "`-p` applies to me" key exists: it would let a narrowed run skip a
workspace-wide gate.

## Audit

`brokkr check --audit` explains the check this invocation would run, then
reports configuration findings. The audit reads the live checkout without
taking the global lock or creating a run log or history row. It skips all
check phases, builds and convention content scans. It warns about commas
in profiling feature lists even when the bench phase would skip a recipe
(see `brokkr man bench-config`).

Planning can query `cargo metadata --no-deps` and the compiler's target
information. It reads the Cargo config chain and uses Git status without
refreshing the on-disk index. Probe commands disable automatic rustup
toolchain installation and Cargo's compiler information cache.

The audit inspects tree policy without applying its edits. If a check would
hide a toolchain pin, rewrite a Cargo config or recover an interrupted edit,
the audit reports an incomplete plan and a finding for any package selector
inspection it had to skip. Independent configuration findings still print.

The audit takes the flags that shape a run (`--profile`, `--gate`,
`--features`, `--no-default-features`, `-p`, `--force-rust`, forwarded
`-- ARGS`) and explains that run. Clap refuses it beside the flags that act on
one: `--json`, `--timings`, `--commands`, `--textlint` and `--script`.

### Plan

The run and the audit share one planner. The audit observes inputs as they
exist when read, so concurrent edits can affect what it sees. The audit
reports doc-only refusals against the planning snapshot.
`check plan: profile NAME (certifies ...)` heads the plan, followed by
these lines.

- Every line the run would announce before its first phase, in order. That
  includes the run-log-only ones (profile header, lint lanes, script checks
  and lint sweeps ruled out by `when`, serial-build reasons), the
  markdown-only and skipped-phase lines, derived or quarantined doctest
  carriers, and the `-p` package-rule and feature-drop announcements.
- One `lane LABEL (tested | lint only): configured ...` line per lane: its
  packages (or the `test_exclude_packages` workspace, or the default
  members), features, target, `resolve` and support builds. This is the
  configured shape; a package that resolves by itself can have fewer features,
  and the feature-drop lines name every drop.
- One `phase NAME: ...` line per phase: `skipped` (profile `skip_phases` or
  the markdown-only tree), `not configured`, `none owed` (every entry ruled
  out by its `when`), `refuses` (a `-p` that reaches no lane), `not run` (with
  the reason), or `planned` with its eligible-lane, rule or check count.
  `script_check` also names the post-test checks a skipped test phase takes
  with it. Planned means planned: an earlier failure can still end a run
  first.

Then comes `textlint: N rules (files selected by path)` and one count per
rule whose paths the audit could inspect. The count is the files the rule's
`paths` select and its `exclude` leaves. The inventory includes tracked
files and untracked files Git doesn't ignore. The audit checks presence only
for paths a selector could use. It omits paths observed absent from disk,
including deletions you haven't staged. `test_code`, `only_if_file_matches`
and binary content can still keep a counted file from being matched.

### Findings

The audit prints each finding as a warning:

- A `paths`, `exclude` or `exempt` glob in `[header]`, `[[textlint]]` or
  `[manifest]` (`shape_exclude` included) that selects no present file. It
  uses the same list as the counts, so a path deleted but still listed by git
  keeps no glob live.
- An exclusion that excuses every file its selector picked, and a
  `[manifest]` scope that leaves no manifest. A `[[textlint]]` finding the
  textlint phase also fails on, because the rule sets `require_live_paths`,
  ends `(fails textlint when run: require_live_paths)`. Whether the phase runs
  is the plan's `phase textlint` line.
- A `[gremlins].include` glob that matches no present file, and a
  `[gremlins].exclude` entry that matches no scannable file (built-in
  extension or `include`) or removes every one. Under
  `[gremlins].disable = true` these are all skipped.
- A `[[check]]` entry no `[test.profiles]` entry references through `sweeps`,
  `extends` or `lanes`, reported only where profiles exist. It isn't dead:
  without a `default_profile` a bare check and `brokkr test` select every
  entry, and `brokkr clippy --sweep` replays any entry.
- Gate-only `[member_check]`, `[bin] install_feature_check`,
  `[[fixture_lint]]`, `[[lint_sweep]]` and user-wide `[[script_check]]`
  entries when no `[test.profiles]` entry certifies `complete`.
- A `test_exclude_packages` entry in any `[[check]]` sweep that matches no
  workspace member.
- Every `[[dependency_rule]]` `from` name that isn't a workspace package,
  every `from_paths` glob that selects no member, and every `except` name that
  `from` and `from_paths` don't select, and every root of a `sweep` rule that
  its sweep doesn't select. The audit lists all of them, where the
  dependency-rules phase refuses on the first. It resolves no graph. Names in
  `forbid` and `allow` are never findings, since absence is never a violation.
- A `[[quarantine]]` `package` that isn't a workspace package, so the entry
  justifies nothing.
- A `[lints] allow_exact` entry whose path is absent under the build root (a
  dangling symlink counts as absent). This is an absence, not a staleness
  verdict: a generated file may be missing until a build makes it.
- `check plan refused: ...` when planning itself refuses (an unknown profile,
  a `-p` under a complete claim). The plan lines stated before the refusal
  still print, under `check plan (incomplete - planning refused)`.

A failed probe reports which part of the audit it prevented. An unreadable
path can prevent a selector finding or count, and a failed Git inventory can
prevent path selectors from being checked. Package selectors and absent
`allow_exact` paths can still be checked when Git fails. Ctrl-C stops the
audit.

The audit can't report two things, because no build-free answer exists:

- A `[[quarantine]]` pattern justifying no pair, or a sited allow that
  suppressed nothing. Both need a run's enumeration or diagnostics, and a
  complete run reports them.
- The `test_code` classifier's notes and refusals. They need the Rust sources
  parsed, and every textlint run already prints them.

An ordinary check prints none of the findings. A user-wide rule legitimately
names paths most trees lack, and an exclusion may reserve a path that's absent
today, so a warning on every run would be noise. The one opt-in exception is a
`[[textlint]]` rule with `require_live_paths`. That rule fails the textlint
phase on its dead `paths` globs and on an `exclude` that excuses everything,
judged by the same code as the audit. The audit ends with `audit: N findings`
and exits 0 whatever it finds.

## Graph

`brokkr check --graph` prints what a check builds and runs, and compiles
nothing. Use it to see what a change of the config or a manifest does: save the
output before and after, and compare the two with `diff`.

It plans the check of every profile, and also the check without a profile
unless `default_profile` rules that out. A line starts with the sweep, the
operation and the profiles that do this, and goes on with one of these:

- **`root UNIT`**: something the operation asks for
- **`unit UNIT needs [UNITS]`**: a crate it compiles, and what that depends
  on. A dependency from another table than `[dependencies]` says so, as in
  `(dev)`.
- **`runs UNIT`**: a test program or a library's doctests that are run
- **`lane KIND`** and **`filter FILTER`**: how the sweep's tests run
- **`the same as in SWEEP`**: the sweep is deduped onto another

A `UNIT` is the package and version, the target, what is done with it, the
profile, the platform and the features that are on:

```text
all test [check] root app@0.1.0 lib:app test test host{default}
```

A line ending in `x2` stands for two crates that differ in nothing shown. The
output has no paths or hashes, so two checkouts can be compared. Two builds are
left out: a fixture's, and the listing of all tests that a complete claim makes
besides its lanes.

brokkr plans under the lock in scratch space and releases the lock before
printing. It leaves stored builds and the workspace lockfile alone. Cargo
can still fetch dependencies. Every build needs an up-to-date `Cargo.lock`.
Run a check first if Cargo needs to create or update it. The graph skips
the check's dependency inventory, so it can miss an unavailable crate for
another platform. brokkr refuses the flags that shape a run.

## Markdown-only shortcut

In a git repo where everything uncommitted is markdown, `check` runs the
`gremlins`, `textlint`, `bench` and `script_check` phases and nothing else.
`bench` stays because a bench's `script_file` can sit beside an included
config file outside the checkout.

The shortcut classifies markdown by extension. This includes pages embedded
in help and markdown compiled as doctests. Run `brokkr check --force-rust`
to verify build effects from a markdown edit.

`post-test` script checks are the exception inside `script_check`. They judge
a test phase, and with none having run they're skipped and counted on a
`script-check: N post-test checks skipped` line, as under a profile that skips
`test`. A `when = "gate"` script check never runs under the shortcut, since
every profile waives it. On a markdown-only tree it runs when a complete
profile does, with the rest of the full run.

brokkr classifies the tree from `git status --porcelain=v1 -z --no-renames
--untracked-files=all`, the same parse that supplies unstaged diagnostic
priority. Staged, unstaged and untracked-not-ignored paths all count, and
`.md` and `.markdown` are prose. A rename record's origin path counts too:
`git mv notes.md src/lib.rs` isn't a documentation edit. Only one of four
outcomes shortens the run:

| Outcome | Meaning |
|---|---|
| `Unknown` | not a git repo, or git couldn't be asked: full run |
| `Clean` | nothing uncommitted: full run, since a clean tree is the state a complete check is for |
| `ProseOnly` | markdown and nothing else: shortened |
| `Code` | anything else: full run |

Planning and convention scans share the file inventory. If Git status fails,
the check log records why brokkr could not classify the tree or prioritize
convention diagnostics. If the priority list exceeds its budget, brokkr
still classifies the tree and shows every diagnostic in scan order.

After scripts finish, a shortened run checks the inventory, the input paths
it observed and the checkout status again. If a path or the inventory
changed, or if non-markdown changes appeared, brokkr refuses the shortened
result. Rerun `brokkr check` on the current tree.

These waive the shortcut:

- `--force-rust`, `--gate`, and any `--profile` (and so any `certifies`
  claim)
- `[test] default_profile`: a project that sets it gets the full run from a
  bare `brokkr check` too
- `--features`, `--no-default-features` and `-p`
- trailing `-- ARGS`

A shortcut that could quietly skip the certifying run would be worse than
none: `--gate` has to mean the same thing on every tree.

A shortened run says so twice, because the announcement has scrolled away by
the time you read the verdict. Up front it prints `markdown-only tree:
running gremlins, textlint, bench, script_check (--force-rust to check the
build too)`, and at the end `check passed (markdown only - build phases
skipped)`. The `--json` trailer has it as `scope: "prose_only"`.

## gremlins

The gremlins phase runs first. It rewrites every banned Unicode character that
has a built-in replacement and fails the check on any that is left. It scans tracked and untracked-not-gitignored files, so new plan
docs are caught before staging:

- files with the extensions `.rs`, `.toml`, `.md`, `.markdown`, `.js`, `.sh`,
  `.py`, `.yml` and `.yaml`, matched case-insensitively
- any file a `[gremlins].include` glob names

The banned set covers:

- invisible and zero-width characters
- non-breaking spaces
- bidi overrides
- em and en dashes
- typographic quotes
- emoji and pictographs: Misc Symbols, Dingbats, the emoji planes, and emoji
  variation selectors

The Arrows block (`U+2190..=21FF`) and the box-drawing and geometric shapes
(`U+2500..=25FF`) are deliberately spared: comments, formatter output and
tree or table rendering use them legitimately.

The repair edits files in place, before brokkr plans the run or starts a
script check. brokkr lists the files it rewrote, repeats their number beside
the verdict, and puts it in the `--json` trailer as `repaired_files`. The Git
index is unchanged, so stage those files again before you commit. No flag turns
the repair off. To keep a file or a character as it is, use `[gremlins]`.

Keep editors from writing the same files during repair. If a write fails,
brokkr tries to restore the original bytes.

A repair interrupted partway leaves a marker at the end of the file: a NUL
byte, `brokkr repair` and a hexadecimal digest. Rerun `brokkr check` with
the same HOME and selection to recover it. Before reading each target,
brokkr checks for its backup under `~/.brokkr/repairs`:

- a file with the marker, otherwise holding only bytes of the two versions,
  gets its original contents back
- a file that is exactly the original or the intended output is kept, and
  the backup is removed
- any other file was written by something else, even one that is a prefix of
  a saved version, so brokkr leaves it alone, fails and prints the backup's
  path

In the last case, reconcile the file by hand, then delete the backup.
When the filesystem reports creation time, brokkr includes it in the backup
name so a new file can reuse the inode number. Backups without that time
can still cause a refusal after reuse.

Only the fixer restores a file from its backup, except that `strip_rustflags`
recovers the Cargo config it is about to edit or put back (see
`brokkr man config strip_rustflags`). An unfinished repair of `brokkr.toml`, a
file it includes or the user-wide config doesn't stop brokkr from starting.
See "Unfinished repairs" under `brokkr man config location`.

The backup starts with two little-endian 64-bit unsigned lengths, for the
original contents and the resolved path. The path bytes follow, then the
original contents and the intended output.

The repair leaves files with invalid UTF-8 untouched. The scan still reports
violations in those files and codepoints with scan-only bans.

`[gremlins]` can include further files (an extensionless `LICENSE`), exclude
files and directories (vendored material) and adjust the banned set; see
`brokkr man conventions gremlins`.

## header

The header phase runs next, only when a `[header]` section is present. A file
matching `[header].paths` (minus `exempt`) must contain `[header].pattern`,
with `{year}` expanded to the current UTC year. The byte substring may occur
anywhere in the file; the phase doesn't check its position. Missing text or a
stale year fails.

## textlint

The textlint phase runs next, only when `[[textlint]]` rules exist. Each rule
forbids a regex on lines of the files it selects. The keys (`allow_marker`,
`except`, `region`, `skip_after`, `test_code`, `must_scan`,
`require_live_paths`, `join_wrapped_use`, ...) are in
`brokkr man conventions textlint`. When a rule with a `test_code` scope
selects any Git-visible `.rs` file, the phase runs `cargo metadata --no-deps`
once to classify the workspace's test code before scanning.

### Context windows

A rule may also have context-window gates: `except_above`, `except_below`,
`require_above` and `require_below`, each `{ lines = N, pattern = "..." }`.
A gate filters a match by the raw physical lines around it. All four behave
the same: the match is suppressed if and only if `pattern` is found within
`lines` lines in that direction, excluding the match line and clamped at the
file edges. The names only document intent: `except_above` reads for a
preceding `#[cfg(...)]` exemption, `require_below` for a required token like
`biased;` after a `tokio::select!`.

Any matching window suppresses the violation; it remains only when every
configured window is clear. Windows read raw text, with no region masking and
no `use`-joining. Since the test is per line, write context patterns that
tolerate fragments (match `madsim`, not a full single-line attribute), so a
rustfmt-wrapped `#[cfg(...)]` still suppresses.

brokkr caps reported source excerpts at 200 characters, including the
trailing `...` when an excerpt is longer. Matching uses the full text.

### Coverage line

A clean run reports what it covered, as `textlint (21 rules, 812 files)` on
the conventions line. A file counts when a rule admits at least one
position with text in scope. The corpus includes tracked and unignored
untracked files.

A rule whose `paths` glob has stopped matching anything still passes, but a
shrinking count gives it away. Two keys make it fail instead:

- `require_live_paths` fails on the dead glob. The failure has no file or
  line: it prints as `[name] require_live_paths: ...` ahead of the file
  violations, and counts among them.
- `must_scan` fails when one of its named sentinel files goes unscanned.

Textlint budgets source bytes, matching work and retained findings. A scan
that reaches a limit reports the path and the limit, prints the findings
already collected and fails as incomplete.

When the test-code classifier refuses or can't run, the phase fails with its
error after printing every finding it could make without it. Only the pairs
the classifier had to decide are withheld (see
`brokkr man conventions textlint`). An interruption, or a file the scan
itself fails to read, ends the phase at once and drops what was found. A file
the classifier fails to read is one of its refusals, so the classifier rule
applies to it.

## manifest

The manifest phase runs next, only when a `[manifest]` section enables a
check; it's off by default. It parses each `Cargo.toml` matching
`[manifest].paths` (minus `exclude`) with `toml_edit` and enforces the
configured manifest conventions.

When `sort_dependencies` is enabled, dependency keys must be sorted within
each blank-line group. Sort dotted assignments like `serde.workspace = true`
alongside ordinary assignments. Sort full headers like `[dependencies.serde]`
separately, with the same blank-line rule.

`shape_exclude` globs excuse a manifest from the structural checks only,
while still sort-checking it. The structural checks are section, crate-type
and package-field order, `[lints] workspace`, and bin and example flags: the
same set a `cargo-fuzz = true` stub skips. `exclude` skips the file entirely.

## bench

The bench phase runs next, only when the config declares `[bench.*]` script
benches or sets `bench_scripts` or `bench_tests`. It reads every bench's Lua
(the inline `script`, or the `script_file` from disk), compiles it with
dellingr and resolves its global names without running any of it. That
catches:

- syntax errors and unreadable files
- a read of a global nothing defines, such as a misspelt builtin or helper
- a script that never assigns `bench`

A script that reads `_G` gets a warning that its names went unchecked. What a
name check can and can't see is in
`brokkr man bench-config validating-a-script`. Every bench is checked. Each
finding names the bench, the file to open and the line, and a clean run
counts the scripts on the conventions line (`bench (3 scripts)`).

With `bench_scripts` set, the phase also refuses every bench whose script is
inline or whose `script_file` lies outside that directory. It refuses every
`.lua` file under it that no bench registers, apart from a module, a
contract-test file or an exemption. Each of these findings names the bench or
the file, without a line (see `brokkr man bench-config bench_scripts`).

With `bench_tests` set, it runs the contract tests under that directory
against virtual hosts, with no build, data or child process. brokkr reports
and skips each test file that also serves as a bench script or library
module, including hard links. Each failed case is a finding naming both
the file and the case (see `brokkr man bench contract-tests`).

The phase also runs on a markdown-only tree. A partial profile can skip it as
`bench` in `skip_phases`. The schema is in `brokkr man bench-config`.

## script_check

The script_check phase runs next, only when `[[script_check]]` entries exist.
This is the default `pre-clippy` stage. An entry can name `pre-test` or
`post-test` to run at that point in the pipeline, or `background` to run
alongside the phases up to the prepare builds (see `stage` in
`brokkr man conventions script_check`).

An entry's `when` decides which runs include it, before any stage runs: every
check by default, or `gate` for complete-claim runs only. Entries left out
are named in the run log and not counted on the stage's line.

### Pass rule

Each entry runs `command` via `sh -c` with the code tree as the working
directory. The shell must exit normally and the selected output must
match `expect`. brokkr accepts any numeric exit code. If a signal kills
the shell, the entry fails.

Under the lock each entry runs in its own process group. See
`brokkr man hygiene` for the foreground, named and background budgets. When the
entry's own deadline fires, brokkr kills its group and fails that entry
(`killed after ...`, with the output captured so far). A killed entry never
passes, whatever it printed first.

brokkr retains at most 1 MiB per stream. For each selected stream, brokkr
must reach end of file within the drain grace and retain the full output.

### Reporting

brokkr attempts every entry in a stage and reports by name any background
entry it could not start. Each failing script prints its retained stdout and
stderr, rendered against the entry's declared `diagnostics` shape. The keys
(`match`, `stream`, `stage`, `diagnostics`, `when`, `note`, `writes`) and what
each failure view prints are in `brokkr man conventions script_check`.

A clean stage reports once rather than per entry: `script-check (21 checks)`
on the conventions line for the `pre-clippy` stage, and its own
`script-check: ok (2 checks)` line for a later stage. The count keeps the line
falsifiable: a stage that quietly stopped running its checks shows a
shrinking number. A partly failing stage prints `script-check: M of N ok`
above the failure block.

An entry that declares a `note` prefix is the exception. When it passes, its
lines with that prefix print as `script-check: NAME: LINE`, so a script can
say it skipped an optional part without failing.

An entry can't run `cargo` or `rustc`, and it runs with a read-only file system
unless it sets `writes = true` (`brokkr man conventions script_check-writes`).
A failing read-only entry says so below its output, since the failure can be a
refused write. Inside a sandbox an entry can run under another restriction, or
not at all (`brokkr man conventions script_check-sandboxes`).

`post-test` entries are skipped when the test phase failed. The test phase
fails fast, so later lanes can be incomplete and a sentinel gate has no
partial-run reading. The coverage audit does run there: it reconciles the
plan against the journal, which a failed run has as surely as a green one.
Every stage shares the one `script_check` phase name for `skip_phases` and
the JSON `failed_phase`; the output names the failing entry regardless.

## dependency_rules

The dependency_rules phase runs next, only when `brokkr.toml` has
`[[dependency_rule]]` entries or a sweep with `requires` or `without`; without
them brokkr skips it silently. It reads
`cargo metadata --no-deps` and fails on configured direct-dependency boundary
violations: `from = "app"` with `forbid = "db"` rejects `app -> db`. Its ok
line counts the rules, the packages they check and, when any sets `sweep`,
the resolved rules.

A rule can scope the forbidden match by dependency `kinds` (`normal`, `dev`,
`build`; default all) and `optional` (`optional = false` requires a dep to be
optional). That expresses manifest conventions like "tokio only as a
dev-dependency". A rule with `allow` instead of `forbid` inverts the
polarity: every in-scope direct dependency not on the list is a violation,
which keeps a leaf boundary closed as new crates appear.

A rule with `sweep` judges what that sweep would build instead, transitively,
whichever sweeps this run selected. Its violations name the sweep, how it
resolves, its target and the shortest path. See `brokkr man conventions
dependency_rule`.

The phase also judges every sweep's `requires` and `without`
(`brokkr man sweeps requires`), and its ok line counts them.

A bad selector fails the phase. brokkr also reports violations from rules
whose selectors resolve.

## publish_cycle

The publish_cycle phase is the last convention phase, after
`dependency_rules`. It refuses a dependency cycle among publishable workspace
members. `cargo build` resolves the whole workspace at once and accepts a
cycle, so every clippy sweep and test lane stays green. `cargo publish`
uploads one crate at a time and needs each dependency in the published
manifest to already exist on the registry, so a cycle has no valid
publication order and fails at release time.

The phase needs no config. It derives cycles only from the local paths
workspace members declare on one another. Such a cycle is never
intentional, and no other phase sees it. It costs
one `cargo metadata --format-version 1 --no-deps`, so it sits in the
always-on tier rather than in a command someone has to remember.

It ignores the CLI `-p` scope: publication order is a property of the whole
workspace, and a cycle a narrowed run hid would reach master.
`brokkr check -p one-crate` still catches it.

The analysis is `brokkr deps`' `publish_cycle` phase, the same function and
renderer, so the two commands can't disagree about a tree. That includes its
two exclusions:

- A version-less dev-dependency is stripped by cargo on publish, so it can't
  close a cycle. One that names a version does, and the finding names it,
  since deleting the `version` key usually fixes things without restructuring.
- `publish = false` members are excluded outright.

An unrecognized Cargo dependency kind on a local edge between publishable
members fails with a metadata error.

See `brokkr man deps` for the full rationale.

A clean tree prints `publish cycle: ok`, unlike `brokkr deps`, which is
silent there: a check phase that printed nothing would be indistinguishable
from one that didn't run. A finding fails the check with the loop rendered as
a chain:

```text
[error]   publish cycle: 1 cargo publication cycle
            nautilus-execution -[dev]-> nautilus-testkit -> nautilus-trading -> nautilus-execution
              dev-dependency nautilus-execution -> nautilus-testkit names a version, so cargo
              publish keeps it; dropping the version key leaves a path-only dev-dep that publish
              strips
              that fix only helps a consumer that keys on the published manifest - a release
              planner ordering every `path =` edge regardless of kind still sees this one, and
              needs the dependency removed outright
```

Every finding closes with a caveat line: the list may be partial, because
cycles sharing a member can surface one at a time (see `brokkr man deps` for
why). Any cycle fails the check, so gating is unaffected. When you use the
output to scope a fix, re-run after each one rather than trusting a single
report as the complete inventory. The phase points at `brokkr deps` for that.
A partial profile can skip the phase as `publish_cycle` in `skip_phases`.

## clippy

The clippy phase always invokes cargo with `--message-format=json` and passes
the resulting diagnostics through ownership, filtering, sorting,
deduplication and rendering. Cargo's pretty-printed text annotates only the
first occurrence of a lint per crate, which is why brokkr reads the JSON.
Cargo's own manifest lints are the one exception: they reach stderr only, as
text, and brokkr parses them into the same model (see "clippy manifest
lints").

The build is what `cargo clippy --keep-going --all-targets SWEEP-FEATURES --
--cap-lints=warn` describes. `--keep-going` and `--cap-lints=warn` make one
run surface every lint across a whole workspace, instead of one error per run
on a large multi-crate graph:

- `--cap-lints=warn` caps every lint at warn level, so a deny-level lint no
  longer aborts its crate's compile. The crate still produces its `.rmeta`,
  so every crate downstream of a linty one is checked too, and the whole
  dependency graph completes in one pass. Genuine non-lint compile errors
  still fail the crate, and `--keep-going` keeps checking the independent
  branches of the graph rather than stopping at the first failure.
- A capped lint lets cargo exit 0, so brokkr decides pass or fail, not
  cargo's exit status. Any clippy diagnostic fails the check, except a
  dependency's warning. brokkr reports a capped `warning` as the error it is,
  in the count and the header; it keeps clippy's `warning:` wording in the
  underlying JSON, and no view shows that wording. Only messages at `error` or
  `warning` level are diagnostics: rustc's spanless `failure-note` ("For more
  information about this error, try `rustc --explain`") isn't.

### Concurrency

The phase makes one build per build shape, or one per package under
`resolve = "alone"`. brokkr groups these runs by the target directory Cargo
resolves under the sweep's environment, so a workspace usually has one group.
brokkr resolves symlinked ancestors even
when Cargo has yet to create the directory. Runs sharing a
directory go one after another in configured order, since cargo would only
queue them on its build-dir lock; the groups run concurrently. Every run is
made and the verdict is decided once all are in, as for a serial phase, so a
lint found early in one group never cuts another group's runs short. The
rustdoc phase groups the same way.

If a build worker cannot start, brokkr warns and runs that directory's chain
on the foreground thread.

Three things make it one group:

- `[test] serial_builds`
- a cargo build dir configured for any lane these two phases run, a
  `[[lint_sweep]]` `env` included
- Cargo config brokkr can't fully inspect; the Cargo invocation then reports
  the unreadable or invalid config files (see `brokkr man sweeps`)

A directory whose identity brokkr can't resolve makes the phase one group
too. Forwarded `--target-dir`, `--config` or `--manifest-path` also makes
test preparation use one group.

### Manifest lints

Cargo's own lints (`[lints.cargo]` in `Cargo.toml`: `unused_dependencies`,
`unused_workspace_dependencies`, ...) never reach the JSON stream; cargo
prints them to stderr as text even under `--message-format=json`. The clippy
phase reads them from there and lists them beside clippy's, under the same
any-diagnostic-fails rule:

```text
error[cargo::unused_dependencies] crates/t/Cargo.toml:25:1 unused dependency `anyhow`
```

brokkr takes a stderr block for a manifest lint only when its `-->` arrow
points at a `Cargo.toml` and it has a lint identity. The arrow alone isn't
enough: cargo's ordinary manifest errors (a bad TOML string, an invalid
version) have the same arrow, and they stay in the captured stream, where
their excerpt explains them.

Cargo names the lint (`` `cargo::unused_dependencies` is set to `warn` ``)
only on its first hit per manifest. Another hit takes the code of a named
block in the same manifest with the same message shape (its backticked names
emptied), and only when that shape names exactly one lint there. An arrow
with no `line:col`, cargo's fallback when it has no span, still locates the
lint by manifest alone.

Test and support builds also read their stderr manifest lints through the
same owner index, so warnings from manifests outside the workspace can be
omitted. Rustdoc doesn't read them, since clippy already reports the same
cargo warning.

Stderr text names no package, so brokkr attributes each lint by the
`Cargo.toml` it names. Cargo prints that path relative to the workspace root
whatever directory it ran in, so a run from a member's parent directory still
prints `crates/a/Cargo.toml`. brokkr resolves it against `cargo metadata`'s
`workspace_root` and looks it up among the members' manifests:

- **A member's manifest** gets that member's package id and follows the run's
  selection like any other diagnostic: `check -p a` reports `a`'s manifest
  and no other member's.
- **The workspace root's `Cargo.toml`** is reported by every run, whatever it
  selected. It holds the workspace's own tables, which
  `unused_workspace_dependencies` is about.
- **Any other manifest** is a dependency's. Cargo runs its manifest-parsing
  lints over every path-sourced package it loads, members or not: a sibling
  checkout, a `[patch]`ed or `exclude`d crate. Its warning, like any
  dependency's, doesn't fail the gate; an error fails whoever owns the
  manifest.

To allow one, use the project's own `[lints.cargo]` in `Cargo.toml`, or
brokkr's `[lints] allow` or `allow_exact`
(`cargo::unused_dependencies@crates/t/Cargo.toml`). brokkr applies a `cargo::`
allow where it ingests the diagnostic, never as a `-A` flag: rustc knows no
`cargo` lint tool, so the flag would itself raise a diagnostic. For the same
reason brokkr leaves `cargo::` names out of the test phase's rustflags.

### allow

The `[lints]` section's `allow` list (`allow = ["clippy::unused_async",
...]`) appends `-A LINT` after `--cap-lints=warn` on every sweep and on
`brokkr clippy`. The listed lints never reach the diagnostic stream, so the
any-diagnostic-fails rule needs no carve-outs. `[clippy]` is an older
spelling of `[lints]`; brokkr unions the two.

This is the escape hatch for driving a foreign checkout under
`disable_toolchain`. brokkr lints with the host's newer clippy, which
surfaces lints the project's own pinned-toolchain CI can't see and its code
can't be expected to satisfy.

The phase announces the allowed lints up front (`clippy: allowing
clippy::unused_async ([lints] allow)`), under `--commands` and in the run
log, so a narrowed gate never reads as a full one. The `-A` flags appear in
the reprinted failing command. Entries must be bare lint names:
`clippy::`-qualified, `cargo::`-qualified, or plain rustc names. The parser
rejects flags. A `cargo::` entry doesn't take the `-A` route; it acts at
ingestion (see "clippy manifest lints").

**`allow` has a known limit.** The injected `-A` flags act at the CLI lint
level, and a source site with its own lint-level attribute can override them.
The observed shape, on clippy 1.98 and nautilus_trader a930c8afe3: a function
with `#[expect(clippy::unused_async, ...)]` still fired the sibling lint
`clippy::unused_async_trait_impl` at error severity, with both
`-A clippy::unused_async_trait_impl` and `--cap-lints=warn` on the command
line. The expectation machinery's diagnostic bypassed both, and the same lint
was suppressed fine at attribute-free sites.

The best reading is a clippy expectation-machinery interaction, not a brokkr
defect. In practice, `[lints] allow` can't be relied on to silence a lint at a
site holding an `#[expect]` for a sibling lint emitted by the same pass. A
minimal upstream repro sketch: an inherent `async fn` with a tail expression
and no `.await`, `#[expect(clippy::unused_async)]`, compiled with
`-A clippy::unused_async_trait_impl` on clippy 1.98.

### allow_exact

`[lints] allow_exact` is the remedy for that shape. Its `"lint@path"` entries
are suppressed on brokkr's side of the pipe instead of the compiler's. brokkr
drops a matching diagnostic (same lint, with or without the `clippy::`
qualifier, and same build-root-relative file) at JSON ingestion. That happens
after clippy has spoken and before the any-diagnostic-fails decision, so no
lint-level attribute at the site can defeat it.

It's deliberately narrow where `allow` is broad:

- one lint in one file, never workspace-wide
- every occurrence in that file, by design, since line numbers drift with
  unrelated edits
- no `-A` injected, so other sites of the same lint keep failing the check

The path half must match the file exactly as clippy reports it, relative to
the tree cargo compiles in. Copy it from the failing diagnostic's location.
A suppressed diagnostic is dropped from both the pass-or-fail decision and the
output; nothing shows it.

The entries' distinct lints are named on the verdict line
(`allow_exact: clippy::assert_is_empty, deprecated`). The scope is stated
here, not on that line. An entry is sited per file in the diagnostic phases
(clippy and rustdoc). The compiling phases (test, coverage enumeration,
member-check) have no per-file mechanism, so there it applies build-wide
through rustflags. `cargo::` entries never reach a build and are marked
`(sited)` on the verdict.

The per-lint file-count summary (`clippy: allowing clippy::assert_is_empty
(59 files), deprecated (3 files) ([lints] allow_exact)`) goes to the run log,
and prints under `brokkr clippy` or `--commands`. Under `brokkr clippy` the
blanket `clippy: allowing ... ([lints] allow)` line is log-only, since its
printed command already shows the `-A` flags. Naming the lints keeps a
narrowed gate from reading as a full one. The paths are already in
`brokkr.toml`, and one line per entry would bury the rest of the run once a
project has more than a handful.

An entry that suppressed nothing across the run draws a
`suppressed nothing (stale entry?)` warning: upstream fixed the site or the
file moved, so delete or re-site the entry. The notice fires only on unscoped
runs. A `-p`-narrowed run doesn't check an entry's file outside the selected
packages, so "suppressed nothing" there proves nothing. `brokkr clippy`
applies the same rule to its one probe shape, and stays silent unless that
shape is unscoped, lints every target (no `--lib`) and uses
`--all-features`.

Each phase judges only the entries it can produce: clippy the non-`rustdoc::`
ones, the rustdoc phase the `rustdoc::` ones. A project without `[rustdoc]`
never judges those.

## rustdoc

The rustdoc phase runs after clippy and before the `pre-test` script checks,
only when `brokkr.toml` has a `[rustdoc]` table (an empty one is enough).
Rustdoc is the one compiler pass neither clippy nor the tests run. Without
this phase a project's `rustdoc::` lints are declared and never evaluated,
and a doc link broken by a file split rots unseen.

The build is what `cargo doc --no-deps --keep-going` describes. brokkr adds
`--document-private-items` when `[rustdoc] document_private_items = true`, and
the sweep's selection exactly as clippy builds it: profile, `resolve`,
packages, features and env. Rustdoc resolves `cfg` like the build does, so
documenting under any other shape would judge doc comments on code that shape
never compiles.

Cargo hands a sweep's `rustflags` to rustc only, so brokkr also places their
`--cfg` and `--check-cfg` entries in the rustdocflags cargo reads (see
`rustflags` in `brokkr man sweeps`). A `--cfg` hook build documents its
hook-only items.

The phase runs once per distinct build shape, deduped and `-p`-intersected by
the same rules as clippy (see "Invocation selection") and through the same
loop, so the two phases can't disagree about what a sweep covers. A
`doc_only` sweep is not applicable
(`skipped (doctest carrier, no build shape of its own)`). It exists to run
doctests, so documenting it would re-report another sweep's diagnostics under
a second label.

If the first rustdoc capability probe finds `--check`, brokkr requests
lint-only mode with `-Zunstable-options --check`. The reported lints are the
same. A lint-only check can leave a placeholder in the doc directory.
Run Cargo's doc command to render the site. Each sweep still runs on an
unchanged check. On nightly, Cargo checks files and environment variables
that rustdoc reports and replays each fresh lint variant's diagnostics.
A warning still fails the check under the same sweep. brokkr also checks
the package files for changes, including changes through symlinks.
It runs rustdoc again if the dependency information lacks the crate root
or you set `RUSTDOC` or Cargo's `build.rustdoc`. Checks that render pages
share Cargo's records across sweeps and can render again after a lint.

Output goes through clippy's formatter: one
`error[LINT] FILE:LINE:COL MESSAGE` line per diagnostic, merged across
sweeps, nothing capped. A diagnostic is tagged with the sweeps that reported
it only when some sweep covering its package didn't, such as a link that
breaks only with a feature off.

Any diagnostic fails the phase, warnings included, as for clippy. Rustdoc's
lints are warn-by-default, so a gate failing only on `error` would pass every
broken link. Suppression happens at ingestion:

- `[lints] allow` drops a diagnostic whose lint code equals an entry exactly
  (for example, `rustdoc::private_intra_doc_links`). Group names match
  nothing. The test phase excludes `rustdoc::` entries from its rustflags.
- `[lints] allow_exact` drops `lint@path` sites. This phase judges the
  `rustdoc::` entries for staleness; clippy judges the rest.

A partial profile can skip it as `rustdoc` in `skip_phases`. The
markdown-only shortcut skips it, and it has a 5-minute ceiling like clippy.

## Exit codes

A profile may declare `certifies = "complete"` or `"partial"` (see
`brokkr man sweeps`). The claim decides the success word, the exit code and
which narrowing is permitted:

| Profile | Success line | Exit on success | Exit on failure |
|---|---|---|---|
| no `certifies` (legacy) | `check passed` | 0 | 1 |
| `certifies = "complete"` | `check complete` | 0 | 1 |
| `certifies = "partial"` | `check partial (...)` | 10 | 1 |

Partial's exit 10 is the point: `brokkr check && git commit` on a partial
profile fails closed, so a loop answer can't silently stand in for a gate
answer. The partial success line lists what was narrowed (skipped phases,
`-p` scope) and never contains the word `passed`. `skip_phases` on a partial
profile skips the named phases and announces them up front.

A `complete` profile rejects `-p` before anything compiles, because a scoped
green says nothing about the packages it left out. It rejects trailing `--
...` test args the same way: a libtest `--skip` or a cargo `--lib` narrows the
real run but not the plan, which brokkr builds from the sweeps' own filters.

The other exit codes:

- **2**: a clap usage error
- **11**: `check incomplete`. All checks that ran passed, but the environment
  kept a script check from running, or from counting under a `complete`
  profile (`brokkr man conventions script_check-sandboxes`). A `--script`
  selection exits 11 too. This is not a pass. Tell the user which entries the
  check names.
- **124**: a time ceiling fired
- **130**: an interrupt

### Disk space warning

Before the verdict, check warns when a filesystem holding brokkr's own state
has under 10% free. That state is the project's `.brokkr` stores,
`~/.brokkr`, and the XDG data and cache directories. The warning names each
store on that filesystem and what shrinks it, or that nothing does, and never
changes the exit code.

Stores on one mount share a warning that shows their lowest reading. If
their free or total space differs by more than 1% of the capacity, as under
separate quotas, brokkr reports them apart.

Check probes the nearest existing ancestor of a store root it has yet to
create. It warns when it cannot read free space. `brokkr env` lists store
sizes. See `brokkr man clean` for the admission gate.

## Sweep log lines

Each sweep describes itself as `PHASE NAME: SHAPE` rather than its full cargo
command, in the run log and on failure only. A passing run never prints
these. The shape is a function of the config and the invocation, identical
run to run, so on green it has no news; what this invocation changed prints
on the `invocation:` line instead (see "Output"). brokkr writes the shape to
the run log with the full argv under it, and to the status line on a
terminal:

```text
[run]     profile tier1: 3 sweeps (default, ffi, live)
[run]     clippy default: default selection
[run]     cargo clippy --keep-going --all-targets ...
[run]     clippy ffi: 4 package entries, +ffi
[run]     test default: workspace -2 package entries, 14 skips, parallel
```

The package part of a shape is the phase's selection for that sweep (see
"Invocation selection"). The default sweep's clippy line above passes no
package flag, so it reads `default selection`, while its test line shows the
`test_exclude_packages` exclusion.

Resolved facts the config doesn't spell out, such as the topology-derived
parallel budget, stay log-only. They are data for a cross-host comparison, not
for reading a verdict.

The full command is about 90% profile boilerplate repeated per sweep. On
nautilus_trader the three `cargo test` lines are about 1,100 characters each,
of which about 900 are the same 14 `--skip` flags from the profile. What
varies is package scope and features, which is what the shape shows.

### Shape

The shape is `PACKAGE-SCOPE[, FEATURES][, rustflags ...][, resolve ...][,
TEST-BITS]`:

- **Package scope**: see [Failures](#failures) for the labels.
  `test_exclude_packages` affects only tests. Clippy uses Cargo's default
  members unless you pass `-p` or set `packages`.
- **Features**: read back out of the request's feature argv, so it can't
  drift from what cargo is handed: `all-features`, `no-default`, `+ffi,live`.
  This is the projection, not the configured list (see "Feature
  projection"). A lane-level line shows the tokens some run of the lane
  passes. A fragment that merely restates the sweep's name is dropped; the
  legacy no-`[[check]]` path names its synthesized sweep `all-features`.
- **`rustflags FLAGS`**: always part of the shape, because the flags give the
  sweep builds of its own, and the log is where an unexplained full recompile
  gets explained.
- **`resolve group` or `resolve alone`**: what resolves together, when that
  isn't the workspace.
- **Test-phase bits**: `N skips`, `include-ignored`, any `--test NAME`
  filters, and the lane (`serial` under the per-test watchdog, `parallel`
  otherwise).

### On failure

Failures print the shape, as `[error] PHASE NAME: SHAPE`. The command goes to
the run log, as `[error] failing command: COMMAND`. It includes its working
directory and shell-quoted arguments. When it names environment overrides,
supply their values in your shell.

One mistake can fail every sweep, and a command can run to kilobytes, so on the
screen they would push the findings away. The command prints there under
`--commands`, and whenever brokkr couldn't write it to the run log. `brokkr
test` and `brokkr clippy` always print it.

The command is reported for the following failures.

- clippy and rustdoc failures, a Cargo that could not be launched included,
  and test failures
- hung tests and parallel-sweep timeouts
- zero-test runs and `build_packages` pre-build failures
- any error leaving a test lane, the nextest lane's `cargo metadata` call
  included

A failure that has printed its full diagnosis (a blown time budget, a failed
pre-build, a lane that couldn't be prepared) ends without the closing summary
message. So every fact, including the package, sweep or test identity, must
appear in the printed block itself. `--commands` prints a failing command again
beside its failure: the line it streamed earlier can't be attributed among
several runs.

### Flags cargo doesn't take

A command brokkr prints is written in cargo's flags, but brokkr's own front end
does the build. Two of the flags are brokkr's, and cargo doesn't take them:

- `--resolve=workspace` or `--resolve=group`: what the sweep resolves together
- `--group=PACKAGE`, once for each package of a group

Take them out to run the command with cargo. Cargo then resolves only the
packages `-p` names, so features can differ from the sweep's.

### commands

`--commands` streams Cargo invocations for sweeps, support builds, test
prebuilds, member-check and fixture-lint. It also shows process-isolated test
invocations and the Cargo metadata queries that nextest, dependency rules
and publish-cycle read. A run the watchdog kills still shows what it was
running. The grouped pass lines use the same format.

`brokkr clippy` ignores the flag and always prints its command, once and
after the run. It's the investigative runner, invoked to find out what a
given target shape does. A green run prints the cargo line. A failing one
prints the shape and `failing command:` pair above, also on spawn failures,
interrupts and deadlines, and doesn't stream the line first as well. Its
ad-hoc sweep is labelled `clippy`, so the pair reads `[error] clippy: SHAPE`
rather than `clippy clippy:`.

### Phase lines

Member-check's green line has only the run's counts and profile
(`member-check: ok (3 members, 3 libs, 2 bins, dev) in 8.1s`, or
`1 of 3 members, ...` under a `-p` that narrowed the set). The constant
explanation of the phase (each member resolved on its own like
`cargo install`, shared lockfile, no codegen) is log-only. Fixture-lint's
line names each fixture's variants, files and expectations.
If a variant changes the fixture lock, the failure names that variant.

## Sweep selection

The invocation decides the sweep set and the libtest filters:

| Invocation | Sweep set | Libtest filters |
|---|---|---|
| no `[[check]]`, no flags | one `--all-features` sweep (legacy default) | none |
| `[[check]]`, no `default_profile`, no flags | every `[[check]]` entry in declaration order | none |
| `[[check]]` + `default_profile = "tier1"`, no flags | the entries `tier1.sweeps` references | tier1's filters |
| `--profile tier1` | the entries `tier1.sweeps` references | tier1's filters |
| `--features X` (or `--no-default-features`) | one ad-hoc sweep, no `build_packages` | the resolved profile's filters (see below) |
| `--group` or `--alone` with `-p` | one ad-hoc sweep of those packages, no `build_packages` | the default profile's filters |

Every row but the ad-hoc one also lints and documents the `[[lint_sweep]]`
entries its claim owes, after the sweeps above. They aren't sweeps of the
test phase.

### Ad-hoc runs

CLI features, `--group` and `--alone` override sweep selection, not run
shaping. Sweep selection decides what cargo compiles. A profile's run-shaping
keys decide which tests run and how: `skip`, `only`, `tests`, `lib_tests`,
`exclude_tests`, `include_ignored`, `test_threads`, `isolation` and `env`. A
test that can't pass in-process can't pass in-process at any feature shape. So
an ad-hoc run inherits the shaping of the profile it would otherwise have used
(`--profile NAME`, else `[test] default_profile`).

It also inherits entry-level `env`, unioned across every `[[check]]` entry,
the same union `brokkr clippy`'s ad-hoc path uses, so the two commands
resolve one shape from one config. brokkr treats an entry `env` as a
build-affecting invariant, such as a var a build script reads or a codegen
toggle. A probe that dropped one could go green having compiled something
other than what the gate compiles. A key two entries set to different values
is a hard config error naming the key. Entry env overlays profile env on a
collision, as on non-ad-hoc sweeps.

brokkr can't tell a load-bearing entry `env` from an inert one, since that
would mean knowing what every `build.rs` reads, so it applies all of them.
This doesn't cover a project whose real invariant is a cargo feature rather
than an env var. An entry `env` that nothing
reads is harmless but proves nothing; don't read its presence as evidence
that a scoped run matched the gate's shape.

The ad-hoc run still takes no `[[check]]` entry, so it inherits no
entry-level `features`, `test_exclude_packages` or `build_packages`. In
particular, `test_exclude_packages` isn't applied: an entry that excludes a
package from its test selection (one that would link libpython, say) will try
to link it here. Exclusions aren't unioned like `env`, because they're a
per-entry selection workaround rather than an invariant, and unioning them
would narrow what a scoped run tests while the rest of the run reads wider.
Prefer a profile when the entry's selection matters. A shape needing an
entry's exclusions and different features at once isn't expressible as any
union, and has no spelling.

A `lanes` profile shapes nothing of its own, since lanes have no run-shaping
fields. An ad-hoc run under one inherits no filters rather than silently
borrowing one lane's.

Every ad-hoc run names what it inherited, `--commands` included (that flag
adds the cargo lines and suppresses nothing):

```text
[run]     ad-hoc features: sweep selection overridden, run shaping from profile tier1
[run]     ad-hoc features: sweep selection overridden, no profile - no test filters applied
```

An ad-hoc run reports no profile in the header or the `--json` trailer,
because it claims no `certifies`. This line is the only statement of its
filters, and without it a red is indistinguishable from a code failure.

### Lanes

A profile with `lanes` resolves to the concatenation of its lanes' sweeps,
with lane-qualified labels (`tier1/default`, `serial/default`). The test phase
runs each lane's entry separately, since contradictory filter sets are the
point. The clippy and rustdoc phases dedupe sweeps that compile the same
thing and log `clippy LABEL: deduped`. The same thing means the same requests
(package selections, resolution boundaries and projected features) and the
same rustflags, env, target, profile and `resolve` (see "Invocation
selection").
`profile` is in the key because `cfg(debug_assertions)` decides which code
exists: a dev and a release sweep of the same features present different lint
surfaces, so brokkr lints them separately.

### brokkr test

`brokkr test NAME` follows the same ladder, with these differences:

- It drops filters, since your `NAME` argument is the filter.
- It has no CLI ad-hoc path; the test runner doesn't accept `--features`.
- Sweeps that would execute identically for the resolved package fold into
  the first, since with filters dropped lane duplicates are identical runs. A
  sweep and its `doc_only` twin never fold, nor do two sweeps with different
  `build_packages` (see "Invocation selection").
- `--sweep` applies before that fold. Its labels are lane-qualified under a
  lanes profile, and numbered in any profile where two sweeps share a label
  (`'all (2)'`, `'a/b/c (2)'`; see `brokkr man sweeps test-lanes`).
