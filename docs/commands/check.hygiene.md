# Process hygiene

This page covers what bounds, protects and reports every locked brokkr
command. "Time ceilings" covers the run, phase and idle ceilings on `check`,
`test` and `clippy`, and the per-test cap. "lock" covers what `brokkr lock`
shows about the holder and the queue, "kill" what `brokkr kill` stops,
"Strays" the stray and orphan reaps, and "guard" the rustc guard.
"Refusals" lists what these commands refuse and how to get past each.

## Time ceilings

Time ceilings bound `check` work under the lock. The test runner applies the
per-test and idle bounds. The check watchdog applies the phase and whole-run
bounds. Run `brokkr env --policies` for a Markdown table of policy defaults
and their override settings. Add `--effective` to see values resolved from
the current host and composed project config. The effective report includes
worktree retention, test concurrency and script bench iteration counts
before any command-specific flags. Both modes skip Cargo probes. Without a
project, `--policies` still prints the table. Adding `--effective` reports
`project cfg: none found` and shows only the host values below the table.

Libtest lanes use brokkr's JSON event stream, and a forwarded `--format` value
can't replace it. Raw passthrough also refuses `--format` and
`--test-threads`; thread counts come from the lane policy.

The `check` whole-run ceiling is 25 minutes from lock acquisition. A wait
behind another brokkr command does not count. Each phase also has its own
ceiling:

| Phase | Ceiling |
|---|---|
| `clippy`, `rustdoc` | 5 min |
| `prepare`, `test`, `member_check`, `fixture_lint` | 15 min |
| `coverage`, `script_check` | 5 min |
| every other phase | 2 min |

The other phases are `gremlins`, `header`, `textlint`, `manifest`, `bench`,
`dependency_rules` and `publish_cycle`.

`prepare` runs on every run that runs tests (see the `coverage` phase and
"Diagnostic continuation" in `brokkr man check`). It gets the test phase's
fifteen minutes because it does the test phase's builds and every listing.
Those builds are every lane's tests, cold on a fresh store. A
ceiling that fires in `prepare` leaves an explicitly incomplete plan
(`plan_complete = false`), never a partial one passed off as whole.

The child clocks apply inside these outer ceilings. Each harness listing
brokkr launches directly gets its own 20s wall limit from launch. Nextest
manages its listing processes under the active phase ceiling and applies
its per-test cap during execution.

Clippy's five-minute ceiling covers hangs. One clippy invocation held the
lock for 1h15m. Warm, the largest consuming workspace finishes in about 20s.

Each phase has a fresh clock. The pre-clippy, pre-test and post-test
`script_check` stages each get five minutes. The whole-run clock covers work
up to the final verdict decision. A deadline due at that point takes
precedence and keeps the shutdown backstop active during output. A verdict
decided before expiry ends the clock before brokkr writes the verdict line and
any JSON trailer. When the watchdog fires, the JSON summary uses the
expired clock for both `failed_phase` and `termination.scope`. A whole-run
ceiling sets `failed_phase` to `null` and `termination.scope` to `"run"`.

Foreground script checks share the `script_check` phase ceiling for their
stage. Each entry gets the time remaining less 10s for cleanup and reporting,
with a 1s minimum. When 1s or less remains, the phase watchdog alone bounds
the entry. With `check --script NAME`, each selected entry gets a fresh wall
limit of 4 minutes 50 seconds. A `background` entry gets the full 5-minute
`script_check` ceiling from its own start and is also bound by the whole-run
ceiling.

The same phase ceilings bound the two commands that share `check`'s
pipelines, with no whole-run ceiling:

- `brokkr clippy` runs under the `clippy` ceiling.
- `brokkr test` runs under the `test` ceiling, restarted for every sweep and
  for every `-N` iteration. A sweep's preparation (its pre-build and its
  `--timeout` enumeration), its rebuild check before running, and each
  iteration get a fresh window of their own, as does a preparation repeated
  after build drift.

### Ceiling kills

When a ceiling fires, brokkr kills the run's processes the way `brokkr kill
--hard` would, not the cooperative way. The cooperative path depends on
whichever runner is polling the shutdown flag, and a run that has overrun by
this much is the one whose runner may not be polling.

The watchdog thread walks up to 65,536 descendants per `/proc` census and
attempts SIGKILL after verifying each process's starttime. Some test children
lead process groups that the lock record omits. The watchdog
keeps sweeping while the run unwinds. `[error]` lines on stderr name the
ceiling and count successful SIGKILL sends in the two initial sweeps. A
`--json` trailer stays the last line of stdout.

The kill doesn't wait for diagnostics. The journal's stop marker, the console
lines and the in-flight listing each run on their own worker thread beside
the kill, so a write or `/proc` read that blocks can't delay it. Between the
two lines, a third lists what was in flight. It shows the descendants still
live when it was read as a tree, with PID, age and command line; since the
kill races the scan, some may already be gone. Under each process, brokkr
included, it lists every file-lock wait `/proc/locks` attributes to it. When
brokkr can resolve the locked file, paths inside the project print relative to
where you ran brokkr. The reported PID names the immediate blocker, which can
be the holder or another queued waiter. Treat that PID as advisory, since an
inherited descriptor can keep a flock alive after the holder exits.

The ceiling names only the phase whose clock ran out. The listing names what
the run was waiting on, which can be something else:

- a `background` script check running beside the phases
- a cargo parked on another cargo's lock, whose `Blocking waiting for file
  lock` line went into a captured stream

The console worker waits two seconds for the listing, since reading `/proc`
can block behind a process wedged in the kernel. Past that, the line says the
listing couldn't be made.

brokkr itself isn't killed. The watchdog raises the shutdown flag and keeps
the subtree dead while the main thread unwinds through its normal exit path.
That path prints `check stopped by its time ceiling in ...` and exits 124
(`timeout(1)`'s convention). A run stopped while it was still planning, and
`check --graph`, print no such line and exit 124 all the same. So the run is
recorded in `brokkr history`, the run log and status line are closed, and the
lock's drop restores a `disable_toolchain` pin.

The main thread may be blocked somewhere no kill releases, or a diagnostic
worker may still hold a log or console lock the unwind needs. If the main
thread hasn't unwound and the workers haven't finished 20 seconds after the
kill, the watchdog takes the backstop. A separate worker times that window,
so a `/proc` sweep that stalls can't hold the backstop off. If that worker
can't start, the watchdog checks the window between sweeps. The backstop
starts a five-second window for a worker to restore the tree policy's edits
(the `strip_rustflags` Cargo config, then the `disable_toolchain` pin) and
record the history row. If a tree edit is still in progress on the stuck
thread two seconds in, the worker restores nothing and says so; the next
locked command in that tree recovers it. The worker reads `/proc` for the
history duration inside that window. The backstop calls `_exit(124)` without joining the
worker, so stdio isn't flushed and exit hooks don't run. Pending journal,
log and console writes can be lost. The kernel releases the flock, and
lockfile readers fail closed on the stale metadata exactly as after a hard
kill.

### Idle ceiling

The libtest runner's 5-minute idle ceiling bounds a group with no test in
flight when no earlier clock fires. This covers cargo compiling or waiting
for a build-directory lock before execution starts. When the idle ceiling
fires, the watchdog kills the group. Its hung-test report names
`(no test in flight)` and includes the usual `/proc` snapshot.

`brokkr test` gives captured Cargo commands in sweep preparation a 5-minute
output inactivity limit. A read from either stdout or stderr restarts it.
Cargo waiting silently on a lock can hit this limit. The `test` phase
ceiling bounds total wall time even during a build that keeps printing.

A `brokkr test -N` repeat run has no whole-run ceiling. Each iteration is
bounded by the idle clock, the per-test one and the `test` phase ceiling.

### Per-test cap

**Every test brokkr runs gets 20 seconds of wall time and no more.
Exceeding it fails the run and brokkr stops.** There is exactly one
exception: `brokkr test --timeout SECS` raises the cap for one resolved test.
The CLI parser hard-caps that flag at 280 seconds.

"Stops" is literal: a blown budget isn't a failing test. A failing test lets
the phase carry on so it can report every failure it can reach. A timeout
means the run is already outside the contract every later measurement
assumes. Whatever wedged it is still there for the next sweep to inherit: a
deadlock, a lock nobody will release, a runaway child.

So a timeout propagates as an error out of the sweep loop and ends the run,
in `check` and in `brokkr test` alike. That includes between `-N` iterations,
where the repeat summary still prints for the iterations that did run.

### Two clocks

Two measurements enforce the per-test cap, because a test can hide in two
ways:

1. **A test brokkr is watching** runs past 20s.
2. **No new test progress** appears for 20s after execution begins. This
   covers a lost start record when brokkr has no test in flight to time.
   A suite start, a test name's first start and its first result refresh
   the clock within a suite.

Before execution announces itself, the idle ceiling covers the quiet window.
Once execution starts, the no-completion clock stays armed for as long as the
runner tracks the live process. A test can print a suite summary itself, so
the summary alone cannot end that clock. It can fire during teardown. A record
that arrives after a ceiling expires can't clear the timeout.

### Timeout reports

A nextest sweep's timeout report is the test's name and what it wrote: the
engine does the kill and takes no snapshot. On every other lane the report
names only what varies per occurrence:

- the clock that fired
- the time it measured against its limit: one number when the kill was on
  time, both when they differ
- whether SIGKILL was sent to the process group, and the child processes
  a reading saw in it. A sent signal is not an observed exit.
- each candidate thread: a thread of the test binary whose name matches a
  test it had in flight. Its line gives the state, wait channel and
  syscall read before the stop, and its state after the stop. It gives
  CPU time and time spent waiting for a CPU between a reading taken a
  few seconds before the deadline and the live one, and over the
  thread's life. It also lists the CPUs the thread may run on. The lines
  are observations, not a verdict.
- brokkr's own concurrency at the deadline: test group leaders not yet
  reaped, and live harnesses in the session. Then the load average from
  the reading, and pressure growth where the kernel reports PSI.
- when the stop and the kill were sent, and how complete each reading was
- the snapshot directory, under `.brokkr/test-hung/`. Its `evidence.txt`
  holds the lines above and every thread of every reading.

brokkr waits at most half a second after the deadline for the readings,
then attempts the kill whether or not they finished. On a kernel before
Linux 6.9, a group whose leader brokkr has already reaped is not
signalled, since its number may belong to another group by then.

A snapshot outlives the run, a later interrupt included. Each new capture
keeps the newest 16 completed snapshots, ranked by their `evidence.txt`
modification time, and removes older ones, best effort. The capture that
triggered the prune is always spared. Entries it doesn't recognize, and
snapshots still being written, stay until `brokkr clean`.

The three clocks mean:

- **Per-test timeout**: a test exceeded its cap (normally 20s), or an active
  stream went that long without new test progress. A shared harness's named
  test is a suspect. An invocation resolved to one exact test gives a
  verified name.
- **Wall deadline**: the run's authoritative bound. It's measured from a
  clock nothing the tests print can reach, so unlike the per-test cap, output
  that swallows a libtest record can't mislead it. No offender is named,
  because expiry says nothing about which test caused it. The tests in flight
  are listed as unverified context: "in flight when the deadline expired" is
  not "caused the timeout".
- **Idle ceiling**: no test in flight for the idle window. A build-directory
  lock held by another cargo can cause this before the first test event.

### Stopping per lane

Stopping on a timeout works differently in two lanes:

- **The parallel-binaries lane** runs a bounded pool of workers over a queue
  of binaries, each waiting for its budget slots before it starts.
  Cancellation covers all lanes sharing that queue through
  `parallel.overlap`. The first binary to exceed its budget sets a
  shared flag, and queued binaries return without starting. Every binary
  already executing sees the flag within one watchdog poll and kills its own
  process group. The journal accounts for tests that never started.
- **The nextest lane** stops at the first failed test of any kind, a timeout
  included, and kills the tests in flight. With `fail_fast = false` on the
  entry an ordinary failure doesn't stop it, and a timeout still does: brokkr
  stops starting tests, though ones the engine had already queued may run,
  and lets those in flight finish under their own caps. Either way a timed-out test is
  a per-test stop that ends the test phase. The engine's `grace-period` is
  `0s`, because a grace period SIGTERMs at the ceiling and SIGKILLs only
  afterwards, which lets a test that blocks SIGTERM outlive its budget.

A parallel worker panic fails the lane. brokkr still reports the binary
results that workers recorded before the join.

### Interrupts

Interrupting brokkr stops the tests too. The libtest runners put their
children in their own process groups, so the watchdog can kill a whole test
tree. That puts them out of reach of terminal Ctrl-C and of `brokkr kill`'s
SIGTERM to brokkr's pid.

So brokkr registers every test group, and the signal handler SIGKILLs every
registered group before anything else. Under `check`'s and `brokkr test`'s
signal guard, the handler then sets the shutdown flag and the run unwinds as
interrupted. Outside a guard, it re-raises the signal and brokkr dies,
taking its tests with it. The nextest engine handles SIGINT and SIGTERM
itself while it runs, and the orphan reap covers its test processes too.

Each libtest runner starts catching signals before spawning. It can register
the group once spawn returns its PID. If a stop arrives during spawn, the
runner checks for it at registration and stops the group before setup
continues.

A SIGKILLed brokkr runs no handler. So `brokkr kill --hard` stops brokkr and
SIGKILLs every process beneath it itself, which reaches a test binary under
cargo. It first verifies every recorded child by starttime, including any
mock a lock record lists, and refuses the whole kill on one it can't verify.
The exception is a recorded process that has provably exited or whose PID now
names another process. brokkr reports the skip and can still kill the holder.

A hard kill started from inside the holder's own work would take down the
shell or job you ran it from. It refuses there before sending any signal.

Before scanning descendants, hard kill sends SIGSTOP to the holder and waits
up to one second for its threads to stop. A debugger stop counts too. If
hard kill can't confirm the stop by then, it reports the timeout, continues
sending SIGKILL, and exits 1.

Hard kill sweeps surviving group members if the recorded leader has already
exited or group delivery did not complete. Two passes each scan all candidate
groups together. Each signal targets one member verified by pidfd, with the
hold's launch cohort (`BROKKR_EXEC`) and matching group membership. Hard kill
reports member verification and delivery failures after trying all targets.

A child missing from the record kill read, because brokkr started it after
the read or had not recorded it yet, is found by the walk while it lives
beneath brokkr. If it leads a group of its own, that group's members that
left brokkr's tree are swept the same way. A group whose leader already
exited or left the tree is reachable only through the record.

Hard kill retains descendant identities before signalling recorded children.
It includes those identities in the first of two fresh sweeps, even if they
reparent. It discards a walk if the holder's pidfd reports exit during the
scan. It checks each new parent link again with the parent pinned and skips
a branch whose link it can't confirm.

Hard kill attempts the remaining targets and exits 1 for an incomplete scan
or a descendant signalling error. A scan is incomplete when something it
could not read may have hidden part of the holder's tree: the holder's own
row, a failed `/proc` listing, a parent that exited during the check, or an
unreadable process that brokkr can't show to be another user's. Another
user's unreadable process gets one line in the output and doesn't fail the
kill, since a `hidepid` mount can refuse all of them. If brokkr can't verify a
retained target at delivery, it reports failure unless it can prove the
generation has gone.

A cooperative stop refuses new work before its fork or just before exec.
A child that passed the last check may start just after the stop, and the
runner stops it during unwind. Cleanup commands such as Git worktree removal
can still start during unwind.

The libtest runners require a parent-death SIGKILL for their direct child.
Linux sends it when the spawning thread dies, including when the kernel's
out-of-memory (OOM) killer kills brokkr. That reaches the test binary on the
parallel lane and cargo on the others. The orphan reap at the next brokkr
command that takes the lock finds surviving processes by the test run token
(see "Strays").

brokkr raises the OOM score of an ordinary child before exec. If the
adjustment fails, the child can still start. brokkr records the first
failure per process in the run log, and prints nothing on the console, so a
host whose procfs refuses the write stays quiet.

## lock

`brokkr lock` says who holds the lock and what it's doing right now. It asks
the holder itself over its control socket. The socket can cross PID
namespaces when both commands can reach it. The global lock lives at
`$HOME/.brokkr/brokkr.lock`. Set `HOME` to an absolute path to use it.
A locked command makes `$HOME/.brokkr` private to its owner. Keep the lock
files and their directory in place while brokkr or its compilers run.

Bare `brokkr lock` prints a summary:

```text
[lock]    elivagar: brokkr bench tilegen
[lock]      held 29m24s, 0.98 cores, RSS 4.1 GB
[lock]      doing: bench tilegen (29m10s)
[lock]    queue: 2, longest wait 12m03s
[lock]      nidhogg 1, piners 1
[lock]    1 serve: nidhogg/server
```

The summary has these parts:

- **Holder**: its project and invocation, how long it has held the lock, its
  processes' CPU rate and memory, and its outermost activities.
- **Queue**: the number of waiting commands, how many of them are cancelled,
  the longest wait, and the number per project, largest first.
- **Serves**: the live `brokkr serve` servers by project and name.

brokkr cuts the invocation and the activities to 100 columns, or to the
window's width if that is less. Problems, such as a holder that doesn't
answer, are in the summary too.

`brokkr lock --full` prints everything brokkr knows, and the rest of this
section describes it. It can't be combined with `--json` or `--live`. A full
report looks like this:

```text
[lock]    elivagar: brokkr bench tilegen
[lock]      held 29m24s
[lock]      root: ...
[lock]      doing: bench tilegen (29m10s)
[lock]               iteration (3m02s)
[lock]      last marker: STAGE2_START (12s ago)
[lock]
[lock]    processes: 0.98 cores, RSS 4.1 GB, hold CPU 1h02m
[lock]       PID  CORES    CPU     RSS     UP    READ  WRITTEN  COMMAND
[lock]      4242   0.98  2m55s  4.1 GB  3m02s  2.1 GB   800 MB  elivagar ...
[lock]
[lock]    queue: 2
[lock]      WAITING   PID  PROJECT  COMMAND
[lock]       12m03s  5120  nidhogg  brokkr check
[lock]        1m48s  5377  piners   brokkr bench parse
```

On a terminal, brokkr cuts the table rows to the window's width, and the
cut ends in `...`. In a pipe or a file every row is whole. A column with
nothing in it is left out.

`brokkr lock` only looks: it opens the lock file read-only, creates no
state directory, and reads a missing lock file as `no active lock`. Neither
`lock`, `kill` nor bare `guard` writes a `brokkr history` row. `brokkr lock
run`, which takes the lock for a command of yours, does (`brokkr man
lock-run`). The lines mean:

- **The first line** is the holder's project and invocation.
- **`held`** is how long it has held the lock. The same line has run N of
  total, the count of mock servers and `draining earlier compilers` when they
  apply.
- **`doing:`** lists the holder's open activities, nested. These are the
  `check` phase in flight (with the lane's status line beside it), a parallel
  lane with its binaries done out of total and each binary in flight,
  measured runs with run N of total, a cargo build, or a download.
- **`processes:`** are the holder's processes, described under "lock
  processes".
- **`hold CPU`** is all the CPU time Linux charged to the hold's
  `brokkr-ACQUISITION_ID` cgroup since entry. This includes the holder and
  work by processes that have since exited or reparented. It's absent when
  the hold has no cgroup.
- **`last marker`** is the latest marker observed among the hold's open
  sidecar captures, with how long ago. Closing a capture removes its
  observation. It's a marker observed, not proof of the child's current
  step: FIFO drains can lag the child.

For cgroup accounting, brokkr needs a writable cgroup v2 mount that resolves
to the holder's current domain. The holder's user must own that directory and
its `cgroup.procs`. Root skips accounting because root ownership alone can't
establish delegation.

brokkr searches the matching writable mounts in mount-table order. After it
verifies a parent, an access or path error before migration lets it try
another mount of that parent. Other entry errors end the search, as does a
failure to verify membership after migration.

If brokkr skips cgroup accounting, it records the reason in the run log, or
prints it when no log is open. If the search exhausts
the matching writable mounts, the reason lists each one rejected, with its
reason. Setup failures warn with the failed operation and its reason. The
command continues with process sampling.

Setup sweeps once through the first verified parent for leftover `brokkr-*`
groups. It visits up to 4,096 directories, including the parent, and descends
up to five levels below it. Brokkr removes a group only when its ownership
attribute matches the acquisition in its name or the filesystem refuses
user xattrs. Groups beyond the sweep limits can remain for later holds.

The holder never waits on `brokkr lock`: the socket serves the latest sample
and starts a fresh one. `brokkr lock` asks once more half a second later when
the first answer had no sample, said a fresh one was being collected, or
reported a sample over two seconds old. If the sample is still that old, the
`processes:` line gives its age.

When the holder reaches its activity tracking limit, the report gives the
number of open activities left out. That count also includes omissions caused
by the report's size and nesting limits.

The sample can omit activities, the latest marker or the holder's status
line while an update is in progress. If a writer panics, the sample can
still read the values the writer left behind.

### Processes

The `processes:` rows list observed descendants, launch token carriers and
members of the hold's cgroup. With a known system tick rate, brokkr compares
two `/proc` scans about a quarter second apart. Every child spawned under a hold
gets `BROKKR_EXEC=ACQUISITION_ID.SEQUENCE`. Its descendants inherit the token,
so brokkr can still find a grandchild that reparented or outlived its parent.

Brokkr counts distinct launch sequences among the top-level rows. The
status extension sends each known sequence as an optional decimal
`x1.proc_cohort` immediately after its `x1.proc` row. Readers ignore
unknown keys and use labels when sequences are unavailable. With more
than one launch, the `LAUNCHED` column shows where each row came from:

- `under STEP` on a process brokkr spawned for that step
- `launched directly` on one brokkr spawned outside any step
- `from LAUNCH under STEP` on one that process started, where LAUNCH is the
  spawned program and its first arguments

The header counts every observed child that exited and waits for its parent
to reap it. The process list gives the number of live rows left out by its
size limit. The same limit applies when the holder's socket is silent.

Treat the list as observed, not complete. A process that cleared its
environment, or work a daemon does on the hold's behalf, isn't in it.

Rows form a tree. A process comes before the processes it started, whose
commands are indented beneath its own. Programs are shown without their
directory, recognized credentials as `<redacted>`, your home directory as `~`
and an argument with spaces in quotes. A process whose parent isn't in the sample, or was cut by the
size bound, stands at the top level. Siblings stay busiest first.

The figures on a row follow these rules:

- A row's CPU rate needs the process in both scans with the same token.
- Unavailable CPU time, CPU rate and process age appear as `n/a`. If only some
  CPU rates are available, the header gives their sum and their count.
- The header shows `hold CPU n/a` if the cgroup's CPU counter is unavailable.
- A row whose RSS can't be read shows `n/a`. When only some RSS values
  are available, the header gives their sum and their count, and `RSS n/a`
  when none are.
- The header adds `procfs scan incomplete` for a partial `/proc` scan, and
  reads `procfs unavailable` when none could be taken.
- The header's RSS counts shared pages once per process.
- `STATE` appears for a process that is neither running nor sleeping.
- `READ` and `WRITTEN` include children the process has already waited for.
- PIDs are printed only when they mean the same thing to you as to the
  holder.

Under a hold, brokkr stamps `BROKKR_EXEC` when it launches an ordinary child.
The nextest lane filters any sweep value for this key. Its test processes
share one launch token for the lane.

### Silent holder

When the holder doesn't answer (a stopped holder, say) and runs
in your namespace, `brokkr lock` samples its processes from your side with
the same scanner. It says so if the hold ended meanwhile. Activities and the
marker live in the holder's memory and aren't available then.

That output opens with `brokkr PID N`, and a line saying the socket gave no
status, why, and whether the holder is stopped. The `LAUNCHED` column names a
launch by cohort number only. A holder in another PID namespace can't be
sampled from here, and `brokkr lock` says so.

### Queue

Waiters take the lock in queue order. A waiter can pass one ahead of it after
observing a full second without a heartbeat change. The passed waiter gets a
new place when it resumes.

`brokkr clean` waits ahead of the ordinary commands, since builds refused for
lack of disk space need it to run before them. It still waits for the
holder, and two cleans keep their arrival order.

When you update brokkr, waiting commands can switch to the new build.
This applies to `check` (except `--audit` and `--graph`), `test`, `clippy`,
`build` and `run` in a project with a `brokkr.toml`. Other commands keep
their build, as do commands that read config from a pipe or device.

The waiter restarts at most once, before taking the lock. It keeps its
process ID, place, wait time and cancellation record. The same heartbeat
rule applies during startup. You can still use `brokkr kill`. The new
build prints a `[lock]` line and continues the wait. It refuses to proceed
if the command no longer needs the lock or its configuration no longer
matches. A command already running finishes with its original build.

If the waiter can't see the installation or the system refuses to execute
it, the original build continues. Once the system replaces the program,
a startup failure ends the command. See `brokkr man run` for how brokkr
recognizes a finished install.

A mutex serializes admission. If a command stops while holding that mutex,
admission waits for it to resume or exit. You can still inspect the queue
and cancel waiters.

After the holder's lines, or `no active lock`, `brokkr lock --full` prints a
`queue:` line with the number of brokkr commands waiting for the lock, and a
row for each in admission order. A row has how long the command has waited, its
project and invocation, and its PID where that means the same thing to you. A
command with no `brokkr.toml` shows as `(no brokkr.toml)` in place of a
project, the holder too. A `ROOT` column gives the state roots when a waiter
has no project, or when one project's commands run under different roots. A
waiter whose cancel committed but which hasn't yet let go has the `STATE`
`cancelled`. One that an identical command is running for has `shares the run`.

An unreadable waiter record shows its token in a warning. brokkr reads
up to 32 MiB per record and 64 MiB across the listing. It also warns if
it can't read the admission order.

Then `brokkr lock --full` prints one `serve:` line per live `brokkr serve` server,
since a serve holds no lock but makes every measurement refuse. It only
looks: the commands that act on them clean what a dead waiter or a stopped
serve left (`brokkr man serve`).

### Identical commands

Identical `check`, `test` and `clippy` commands that wait for the lock together
run once. The first to get the lock runs, and the others print what it printed
and exit with its status. This needs a `brokkr.toml`.

A waiter can pick up a result even if the run began while it was
restarting. It accepts the result only if it now runs the same build
as the command that produced it.

Only commands that were queued before that run began share it. One queued
later runs for itself, so its result is never older than its own arrival.

Commands are identical when all of these match:

- the arguments, the working directory and the checkout
- the configuration, as each command read it before it queued
- the installed brokkr
- the environment, apart from the variables that name the calling agent, its
  session, the terminal or the desktop

brokkr treats the settings of agent harnesses as interchangeable: every
variable that starts with `CODEX_` or `CLAUDE` is left out, for example, and so
is a `PATH` entry under `.codex` or `.claude`. A test whose result depends on
one can get the result of another agent's run. Two kinds of harness can set
variables that are not their own, such as `LC_ALL` or `RUST_BACKTRACE`, to
different values. Their commands then don't match, and each kind runs once.

A waiting command prints nothing of the shared run until it has ended. These
cases end differently:

- **The run is interrupted or killed**: it has no result to share. The next of
  the waiting commands runs, and the rest share that run.
- **The run's recorded output passes 64 MB**: each command runs for itself. The
  record has a few bytes for each message besides its text.
- **You cancel a waiting command**: the run and the other commands go on.

Commands in different sandboxes share too. brokkr can't know what a sandbox
changes, so it goes by the result:

- **A pass** counts for every waiting command. A test that skips itself in a
  sandbox therefore passes for a command outside it.
- **A failure or an incomplete check** from outside any sandbox also counts for
  every command. The run must be in the host's own mount, network, PID and user
  namespaces, with no system call filter. From inside one, it counts only for commands whose sandbox
  looks the same. Any other command says so and runs for itself, and commands
  still waiting share that run.

A sandbox looks the same when its mounts, capabilities, limits, network
interfaces and system call filter mode match. brokkr can't read the rules of a
system call filter or of Landlock, so it doesn't see a difference there.

The global command history has a row for each command, with the shared run
counted as time spent waiting.

### JSON

`brokkr lock --json` prints the holder and the queue as one JSON object on
one line of stdout, without processes or serves:

- **`state`**: `free` or `held`.
- **`holder`**: `project`, `command`, `args`, `root`, `draining` and
  `held_s`. It's null when the lock is free, and also when the lock is held
  but the holder's record can't be read, so test `state` to learn whether
  the lock is free.
- **`queue`**: the waiting commands in admission order. Each has `cancelled`,
  `shares_run` and `waiter`. `shares_run` is true while an identical command
  runs for it. `waiter` has `project`, `command`, `args`, `root` and
  `waiting_s`, or is null when its record can't be read.

`args` is the whole invocation, quoted for a shell. `project` is null for a
command with no `brokkr.toml`. `held_s` and `waiting_s` are whole seconds,
or null when unknown. A `root` that isn't UTF-8 has replacement characters.
If brokkr can't inspect the lock or the queue, it prints no object and
exits 1.

### Live

`brokkr lock --live` keeps running and prints one JSON object per line
whenever a command enters the queue, takes the lock, releases it or leaves
without it. It takes no lock and is in no queue, so it can run beside a
measurement, and `brokkr kill` doesn't stop it. It ends when you stop it, or
with exit 0 when whoever reads its output goes away. A stream looks like
this, with the IDs shortened here:

```text
{"event":"version","version":1}
{"event":"acquired","at_unix_ms":1798480000120,"id":"5f0c...","project":"elivagar","command":"bench","args":"bench tilegen","root":"/work/elivagar"}
{"event":"ready"}
{"event":"queued","at_unix_ms":1798480031007,"id":"a91e...","project":"nidhogg","command":"check","args":"check","root":"/work/nidhogg"}
{"event":"released","at_unix_ms":1798480044310,"id":"5f0c..."}
{"event":"acquired","at_unix_ms":1798480044395,"id":"a91e...","project":"nidhogg","command":"check","args":"check","root":"/work/nidhogg"}
```

The first line is the version of this format. The lines up to `ready` are the
starting state: `acquired` for the holder, then `queued` for each waiting
command in queue order, with the times those things happened. Every later
line is a change:

- **`queued`**: a command began to wait. Each command that takes the lock
  queues first, also when the lock is free.
- **`acquired`**: a command took the lock. It replaces whatever holder the
  stream showed before.
- **`released`**: the holder is done with the lock.
- **`left`**: a waiting command is done waiting and never had the lock. It gave
  up, was cancelled, or got the result of an identical command.
- **`gap`**: the stream fell too far behind and can have missed commands that
  came and went. The holder and the queue are right again within about a
  second. It has a time and no ID.
- **`binary_replaced`**: a new brokkr was installed over the one that prints
  the stream, which goes on as it was. Start it again to run the new one. It
  has a time and no ID.

`at_unix_ms` is in milliseconds since the Unix epoch. `id` is the same from a
command's first line to its last, and a command that takes the lock several
times has a new one each time. `project`, `command`, `args` and `root` are as
in `--json`. Ignore events and fields you don't know, since a later brokkr can
add some without a new version.

These cases need care when you read the stream:

- A command that is killed can't report it. brokkr notices within about a
  second and prints `released` or `left` with the time it noticed.
- A command cancelled just as it takes the lock has `acquired` and
  `released`, though it did no work.
- The order of the `queued` lines isn't a promise of who goes next.
- When the lock is held but its holder's record can't be read, the starting
  state has an `acquired` whose fields are all null. The next `acquired` can
  be the same hold under its ID, and the next `released` ends it whatever ID
  it has. Take that ID out of the queue too.
- A waiter whose record can't be read has an `id` and null for the rest.

If brokkr can't inspect the lock or the queue when it starts, it exits 1
without a `ready` line.

## kill

`brokkr kill` stops your own project's brokkr commands, never another
project's unless you ask. Several projects share one host and one lock, so a
kill meant to cancel this project's queued command must not take down another
project's holder and let the queued one run.

The scope is the `project` key of `brokkr.toml`:

- A second checkout of the same project, or a `--commit` worktree, is the
  same scope.
- Without a `brokkr.toml`, the scope is the commands run with none under the
  same state root (the working directory). So two directories of one
  unconfigured repository are two scopes.
- Where a `brokkr.toml` is present but doesn't load, a bare kill can't know
  the key and refuses.
- `--project NAME` takes the commands of the project with that key instead,
  and `--all` takes every project's.

In the scope, kill does three things, in order:

1. **Queued commands are cancelled.** Every brokkr command waiting for the
   lock is recorded in the lock queue before it prints its wait line. A kill
   marks the scope's records cancelled, without a signal, so it reaches a
   waiter in any PID namespace. The waiter prints that it was cancelled and
   didn't run, and exits 130 (`lock run` exits 125 before launch, see
   `brokkr man lock-run`). A cancelled waiter never runs, even one that was
   stopped or had just won the lock. Kill waits up to two seconds for the
   cancelled waiters to let go and says which haven't. A kill covers every
   command that had printed its wait line before it started; one starting at
   the same moment can escape it.
2. **The lock holder is stopped when it's in the scope**, read after the
   cancels. Without `--hard`, that's the cooperative stop over its control
   socket (`brokkr man measure run-lifecycle` has the protocol, `brokkr man
   run` what `run` and `bench` do with it). With `--hard`, it's the SIGKILL
   of the holder and everything beneath it. `--hard` changes only this step;
   queued commands are cancelled the same way with or without it. A holder
   outside the scope is left alone, and kill names it and the form that would
   stop it (`--project NAME`, or `--all`).
3. **Serves are listed, not stopped.** A `brokkr serve` whose start returned
   holds no lock and is no command in flight. Kill prints each of the scope's
   live serves as left running, with the `brokkr serve --stop id:TOKEN` that
   stops it. A serve still starting holds the lock and is stopped like any
   holder, taking the server it was starting down with it.

Queued commands outside the scope are listed as left waiting. Say a nidhogg
checkout has a serve running and a `brokkr check` holding the lock. There,
`brokkr kill` stops the check, cancels any other queued nidhogg commands, and
leaves the server running, saying so. Another project's queued commands keep
their places.

Kill reports queue and holder errors after attempting both steps and listing
serves. It gives each failure its own line and names the stop target by project
and acquisition ID when available. Hard kill reports each failed signal
attempt or stop-confirmation timeout once, in that final report. It exits 0 when everything in its scope
was stopped or cancelled, including when there was nothing to stop. It exits
1 in these cases:

- The queue or holder state couldn't be inspected.
- A stop failed, a refused or failed signal included.
- A holder or queued command couldn't be placed in or out of the scope,
  because its record can't be read. Under `--all` an unreadable holder record
  fails too: the holder is in scope but can't be addressed.

After the holder commits to stopping, a failed self-`SIGTERM` prints a warning.
The commitment still takes effect when the holder next checks it.

Hard kill and the direct SIGTERM fallback claim the acquisition before they
send a signal. The holder waits for a direct stop to finish before it
retires that acquisition. If the acquisition changes before the claim, kill
reports the release. If it cannot verify the claim, kill refuses the signal.

A read-only state directory still lets kill stop the holder over its socket.
Cancelling a queued command needs permission to rename its waiter record.

## Strays

brokkr assumes every cargo on a development host runs through it. A cargo
running outside brokkr competes with whatever is being measured. It also
takes cargo's build-directory lock, on which brokkr's own cargo then blocks
with nothing to time out (a rust-analyzer `cargo check` once held it for over
an hour).

brokkr reaps such strays only on positive evidence that they block it, at two
points:

- During a stalled compile-lease drain, it reaps Cargo-family processes with
  a visible share of the host-wide compile lease.
- Under the hold, it reaps Cargo-family processes holding a Cargo
  directory lock, and running build scripts, in the command's known build
  directories. That is the isolated worktree target when there is one,
  otherwise the first of `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` and
  `<build root>/target`, plus `CARGO_BUILD_BUILD_DIR` when set. A Cargo
  configuration file's target directory isn't consulted for live builds.
  Each historical checkout gets its own reap before use. Starting inside a
  slot uses the same verified target. Live builds skip the nested
  `brokkr-worktrees` directory.

The directory reap checks the nearest enclosing build store. It skips
processes in a store in use under a different global lock. A previous
command still writing history under the same `HOME` doesn't prevent
recovery. brokkr also checks running build scripts when their parent
has already exited. Keep Cargo profile directories inside the store.
A symlink outside it can prevent brokkr from recognizing a live build.

Before Cargo takes its locks and between build phases, brokkr can also
reap a visible `brokkr-cargo` holding its attempt directory lock. The
attempt must have lost its owner. Retry outside the sandbox with the same
home, target and front end executable. If brokkr can't verify the executable,
request or lock, it leaves the process alone.

Each recovery scan waits up to 3s for surviving front ends to release
their attempt locks. A busy attempt stops recovery for the whole store,
even for another project or profile. The command can take longer.
Metadata queries and the compile lease drain can delay it before recovery.

A build script or helper doesn't inherit this lock. If the front end
also died, a hidden script can still write while another build runs.
Use `brokkr strays` on the host to inspect survivors. Review the list
before using `brokkr strays --kill`, which applies across projects.

A cargo elsewhere on the host, or a rustc left running by a dead cargo, is
not reaped automatically. Use `brokkr strays --kill` for those.

brokkr kills leaves first and prints one `[strays]` line with signal totals
and a bounded sample of command and starter names. Failed deliveries include
a sample of PIDs and reasons. The reap follows these rules:

- This brokkr, its ancestors and its descendants are always spared, as is
  work owned by a verified lock holder. A matching launch token protects
  the process and its descendants even after the launching parent exits.
- rust-analyzer itself is never killed, nor are the process trees of `cargo
  metadata` and formatters (`cargo fmt`, `cargo-fmt`): they take no build
  lock and compile nothing.
- Every signal goes through a verified process handle, so a reused pid is
  never hit.
- A process table read only in part is recorded in the run log, and the
  reap still acts on the candidates whose ancestry and identity it can
  verify.

A separate reap on each fresh hold kills orphaned test processes. These are
tests left running by a brokkr that died without a handler (the OOM killer).
The reap finds them by the run token every test child has, not by name.
It signals leaves first and rescans for survivors before removing each
registration. The scan covers processes visible in the reaper's namespace.
If procfs uses a different PID namespace, the scan fails, or a relevant
parent chain has a gap, the reap keeps the run registrations for the next
hold.

`brokkr strays` is the by-hand form, host-wide: it lists the eligible
same-user Cargo-family processes it can verify in its visible PID namespace.
After a partial process scan it warns once and makes no claim that nothing
was found. With `--kill`, it lists then kills. It exits 1 if a selected
process couldn't be verified or signalled; an empty list, or targets already gone, count as success. It
doesn't list orphans, and it works with no `brokkr.toml`.

## guard

The rustc guard enforces compile admission when cargo uses it.
`brokkr guard --install` enrolls the `brokkr-rustc-guard` shipped beside
brokkr as `build.rustc-wrapper` in cargo's home config. Overrides in cargo's
environment or other config can select a different wrapper.

While a brokkr holds the lock, the guard admits a compile only if it
descends from that hold, which means it has the hold's capability in its
environment. With no hold, everything compiles. The guard always admits pure
compiler-information queries, such as `rustc -vV`, because cargo caches a
refused probe, including one reached through a `rustc-workspace-wrapper`
behind the guard. A `--print` request that requires compilation still needs
compile admission. brokkr's own host probes run through the whole wrapper
chain, so the guard has to match your brokkr. `brokkr guard`, and the
first lock acquisition of each brokkr process, warn about an older guard
enrolled in cargo's home config, or a home config they can't read. Each lock
acquisition, `brokkr guard`, and every compiler query brokkr itself sends
through Cargo's wrapper chain also check a brokkr guard that chain selects
some other way: by `RUSTC_WRAPPER` or `RUSTC_WORKSPACE_WRAPPER`, a project
`.cargo` config or a sweep's `env`. Each warning names the selection and is
said once. Lane preflight also checks guards as described below.

The guard follows these rules:

- `BROKKR_CARGO=1` is the human escape hatch for one invocation. The guard
  accepts any nonempty value. brokkr leaves the key to the caller.
- The guard refuses every compile beneath a script check or the command of a
  `brokkr lock run`, with or without the hatch (`brokkr man lock-run`).
- A poisoned probe cache seen outside brokkr is cured by
  `CARGO_CACHE_RUSTC_INFO=0 BROKKR_CARGO=1 cargo ...`.
- brokkr rejects `BROKKR_HOLD_NONCE`, `BROKKR_COMPILE_LEASE` and
  `CARGO_CACHE_RUSTC_INFO` in sweep and test profile `env` tables. Leave
  these keys and `BROKKR_EXEC` to brokkr in Cargo config and build scripts.
- A fresh acquisition drains compiles admitted earlier, and can **fail** if
  they don't drain in time. It reports that rather than measuring alongside
  them.
- The guarantee is conditional. Compiles that take part in the lease protocol
  are excluded from protected work, but `BROKKR_CARGO` and a guard whose lock
  files are unreachable (it fails open) can overlap it. If the guard can take
  a lease but can't verify the holder, it compiles silently and keeps the
  lease. If it can't take the lease, its warning gives the cause.
  A relative `HOME` triggers this warning and the guard uses no lock files.
- Enrolling costs one full rebuild per target dir, once. The wrapper is part
  of cargo's fingerprint, which is also why brokkr never bypasses it for its
  own builds.

Bare `brokkr guard` reports enrollment in cargo's home config and the
general and workspace wrappers cargo selects from the current directory and
environment. Each selection shows the configured spelling, its source and
the first candidate executable for it: a path anchored where Cargo anchors
it, or the first regular executable file for a bare name on the PATH Cargo's
`[env]` leaves. A failed lookup says why. It's a static inspection: a
candidate whose interpreter is missing makes the kernel's own search move on
to a later PATH entry. The inner wrapper is looked up as brokkr sees it; the outer
wrapper may run it from another directory or PATH. The guard check
handshakes the same candidate. An empty setting disables that wrapper. If the highest-priority file value
has the wrong type, brokkr names that file even with a wrapper environment
variable set.
The report assumes cargo is invoked without command-line config overrides.
`--install` also reports the selection after enrollment. Both report problems
with the enrolled guard when they check its protocol. Locked commands warn
about a stale enrolled guard. Before a lane launches Cargo, brokkr also
checks guards selected by its prepared environment and discovered Cargo
config files. The check runs even when brokkr needs no compiler query for
that lane.
`--install` refuses to overwrite a wrapper brokkr didn't
write (sccache, say), and `--remove` unsets brokkr's own. The command works
with no `brokkr.toml`.

`brokkr-rustc-guard` exits 1 when it refuses a compile, 2 when called
without a wrapped command or when it can't write its handshake, and 127
when it can't exec the wrapped compiler. The handshake uses stdout and
diagnostics use stderr.

### Descendant refusal

A locked brokkr started beneath a command that holds the lock refuses rather
than waits. Examples are `brokkr run brokkr -- test NAME`, or a test that
shells out to brokkr. Such a brokkr would wait on the lock while
its ancestor waits for it to exit. Instead it recognizes the inherited
capability and refuses at once, naming the holder.

Run the inner command outside the outer one; for brokkr itself, invoke the
built `target/debug/brokkr` directly. A brokkr started from inside an
admitted compile (a proc macro shelling out to cargo) refuses the same way.
So does one started from a script check or beneath `brokkr lock run`, whether
or not the lock is held.

## Refusals

The table lists what the lock, `kill`, `strays` and `guard` refuse, with the text
brokkr prints after `[error]`. Words in capitals stand for values brokkr
fills in:

| Message | Cause | Fix |
|---|---|---|
| `config: HOME is relative. Set HOME to an absolute path` | brokkr requires a working-directory-independent [per-user state location](../brokkr.toml.md#user-config). | Set `HOME` to your absolute home directory and rerun. |
| `PATH/brokkr.toml does not load, so a bare brokkr kill cannot know this project's key` | A bare `brokkr kill` found a `brokkr.toml` that doesn't load, so it has no scope (see "kill"). | Fix the config, or name the scope with `brokkr kill --project NAME` or `--all`. |
| `lock: cannot verify the holder shares this PID and time namespace` | `--hard` signals by PID, and the holder's PIDs mean nothing in another namespace. The holder is sandboxed, or its record or your `/proc` doesn't show the namespaces. | Run `brokkr kill` without `--hard`, or stop the session that owns the holder. |
| `lock: ROLE PID N: identity could not be verified from this namespace - ... no signals were sent` | `--hard` couldn't verify a recorded process by starttime, so it sent nothing (see "Interrupts"). The same suffix follows `could not open a pidfd` and `process changed identity during verification`. | Run `brokkr lock` to see the holder, then retry, or use `brokkr kill` without `--hard`. |
| `lock: ..., and the holder runs in a PID or time namespace this process cannot verify` | The holder didn't answer its control socket, and the direct SIGTERM fallback needs your namespace. | Stop the session that owns the holder, or run the kill from the holder's namespace. |
| `lock: cannot claim acquisition ID for a direct stop` | The termination file is unavailable or a stop already claims the acquisition. | Run `brokkr lock` to see the holder. Retry, use the cooperative stop, or stop the session that owns the holder. |
| `lock: caller is in the hard stop tree` or `caller shares a hard stop target group` | You ran `--hard` from inside the work it would kill. | Run it from a separate terminal outside the job, or use `brokkr kill` without `--hard`. |
| `lock: cannot verify the caller's process group` | Kill couldn't read its own entry in `/proc`. | Run it where `/proc` is mounted and readable. |
| `lock: stop delivered but not confirmed` | The holder got the stop but didn't answer, and kill couldn't confirm that it released the lock. | Run `brokkr lock` to see whether it is stopping. Use `brokkr kill --hard` if it is wedged. |
| `lock: the lock is held, but its holder's record cannot be read` | brokkr couldn't read a live holder record within the 32 MiB limit, so kill couldn't determine its scope. | Wait a moment and rerun `brokkr kill`. |
| `lock: cannot take the brokkr lock independently while the hold you were started under is active` | A locked brokkr was started beneath the command holding the lock (see "Descendant refusal"). | Run the inner command outside the outer one, or invoke `target/debug/brokkr` directly. |
| `lock: refusing to take the brokkr lock from inside a compilation brokkr admitted` | A build script or proc macro ran brokkr inside a compile the guard admitted. | Run the brokkr command outside the build. |
| `lock: refusing to take the brokkr lock beneath brokkr lock run` | The command of a `brokkr lock run` started a brokkr that needs the lock. | Run the brokkr command before or after it. |
| `lock: compilation leases did not drain within Ns` | A compile admitted before this hold still holds its lease (see "guard"). | Run `brokkr strays` to find it, stop it, and rerun. |
| `lock: cannot record this command in the brokkr lock queue` | brokkr couldn't join the queue. Later queue failures include a failed heartbeat, admission update or claim. | Fix the cause in the parenthesized error, then rerun. |
| `cancelled by brokkr kill while waiting for the brokkr lock; this command did not run` | A `brokkr kill` in this command's scope cancelled it while it was queued (see "kill"). | Rerun the command. |
| `stopped by brokkr kill; this command starts no new work` | A `brokkr kill` stopped this command, and it then tried to take the lock or start work under it. It exits 130, except that `lock run` exits 125 before launch. | Rerun the command. |
| `an earlier build front end still holds PATH after 3s` | A front end still holds its attempt lock, possibly in another PID namespace. | Retry outside the sandbox. Use `brokkr strays` there to inspect survivors. |
| `strays: cannot verify the local PID namespace` | `brokkr strays` couldn't verify that procfs numbers its own PID namespace. | Rerun from a shell with procfs mounted for its own PID namespace. |
| `strays: cannot check build store PATH (REASON)` | The store gate stayed busy for 5s or brokkr couldn't check ownership. | Wait for competing commands to finish, check the reported path and retry. |
| `strays: cannot scan processes (REASON)` | The process scan failed or couldn't trace this command's parent chain. | Fix the reported cause and rerun. |
| `strays: cannot verify the brokkr lock holder` | The holder couldn't be verified, or changed during the scan. | Run `brokkr lock` to inspect the holder, then rerun. |
| `stopped by its time ceiling` | A `check` run or phase overran its ceiling (see "Time ceilings"). | Read the in-flight listing above it to find what was waiting, and fix that. |
| `config: PATH already sets build.rustc-wrapper = "WRAPPER" - refusing to overwrite a wrapper brokkr did not write` | `guard --install` found another tool's wrapper, sccache say. | Remove that wrapper from the cargo config yourself, then rerun `brokkr guard --install`. |
| `config: PATH already sets build.rustc-wrapper to a brokkr guard from another install` | Another brokkr install's guard is enrolled. | Run `brokkr guard --remove`, then `brokkr guard --install`. |
| `config: cannot enroll GUARD: Cargo's build.rustc-wrapper requires a UTF-8 path` | Cargo's config cannot represent the guard's path. | Install `brokkr` and its guard at a UTF-8 path, then retry. |
| `config: GUARD not found next to the running brokkr` | `brokkr-rustc-guard` isn't installed beside `brokkr`. | Run `brokkr install` in the brokkr repository. |
| `config: build.rustc-wrapper = "WRAPPER" is not a brokkr guard - refusing to remove a wrapper brokkr did not write` | `guard --remove` found another tool's wrapper. | Leave it, or remove it from the cargo config yourself. |
| `PATH exists but cannot be read; cargo would read it instead of CONFIG once it can` | A legacy `config` file in `$CARGO_HOME` exists but can't be read. | Fix or remove the legacy file, then rerun. |
| `PATH is not a regular file; brokkr only edits a regular file` | The cargo config is a directory or other special file. `is a dangling symlink` is the same refusal for a broken link. | Replace it with a regular file, or point the link at one. |
