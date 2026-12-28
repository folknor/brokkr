# Measure harness

This file covers brokkr's child capture, sidecar sampling and the SQLite
lifecycle its local stores share. Script benches are the only measuring
path, and the bench store (`reference/bench-store.md`) is the only store of
measurements. Their runner is in `src/bench/runner/` and its resource
contract is in `reference/bench-resources.md`. For command usage, see
`docs/commands/measure.md` (`brokkr man measure`). "Key files" maps the
modules.

## Key files

The plumbing is spread over these modules:

- `src/output/child.rs`: the shared child supervisor.
- `src/process/owned_child.rs`: the owner of a spawned child, under that
  supervisor and the test runner's.
- `src/sidecar.rs`: the `/proc` sampler, `SidecarFifo` and
  `MeasurementTunables`.
- `crates/marker-fifo/`: the FIFO record codec and its frozen corpora.
- `crates/marker-report/`: the producers' report beside the FIFO, both ends.
- `src/sidecar/delivery.rs`: what that report says against the lines framed.
- `src/process/directory.rs`: the pinned procfs directory used for sidecar
  sampling and lock-wait snapshots.
- `src/sidecar/namespace.rs`: FIFO naming and the legacy project-state sweep.
- `src/sidecar_fmt.rs` and `src/sidecar_fmt/compare.rs`: `brokkr sidecar`
  rendering and `--compare`.
- `src/sqlite_store.rs`: brokkr's side of the SQLite lifecycle, the pinned
  read views and the `DevError` conversion.
- `src/hotpath.rs` and `src/hotpath_fmt.rs`: the hotpath report types and
  parser, and their rendering.
- `src/lock/service.rs`: the holder's control socket.
- `src/shutdown.rs`: `SigtermGuard`.
- `src/oom.rs`: the child's OOM-killer preference.

## SQLite store lifecycle

The `brokkr-sqlite` crate (`crates/sqlite/`) owns the connection policy,
checked journal modes and migration transactions for the CLI and results
server. The existing-file open returns absence only when the path is
missing. Inspection and SQLite errors propagate to the caller. Each store has an application ID and
recognizes its historical schema by table and column signatures.
Writable migration records the application ID and version in the same
transaction. A failed rollback is reported with the error that caused it.

brokkr's side of that lifecycle is `src/sqlite_store.rs`: the `DevError`
conversion, `pin`, and the `read_view` and `typed_view` read paths.
Command history, the visual stores and the check runtime budget open
their files through it. A read pins the file at its first read, and a
query on an older schema upgrades a private in-memory copy, never the
file. Only a writable command migrates the file itself. A visual store may
also hold a `brokkr_imports` table from its one-time import of the retired
`results.db`; nothing reads it. A bench warns if it can't read the
previous command for provenance and still records its start time.
The default history listing limits rows in SQL. `history --all` collects
the full selection so it can align columns across the listing.

## Child supervisor

The shared supervisor in `src/output/child.rs` decides when a child is
observed, when it is stopped, how long a stop may take and which `Ending`
that makes. The test runner has a supervisor of its own, with a watchdog
thread. Neither waits for, signals or reaps a child itself. Both leave that
to the owner in `src/process/owned_child.rs`, described under "Child
ownership".

Each round of the shared supervisor looks at the child and then calls the
observer with what it saw, a `Wake`:

- `Tick`: the child was running.
- `Exit`: it has exited. An exit found while the ending is still open gets
  this once, before the supervisor settles on one, whether a pidfd wake, a
  tick or the deadline's own check found it. A child already being ended by a
  marker or a stop exits without it.
- `Withheld`: the exit was observed and the kernel still holds the status
  back, as it does while a tracer has it.

`supervise_measured`, the entry the sidecar uses, can also be given an
`InputWake`, and then has two more:

- `Input`: between ticks, the watched FIFO has something to read, or the last
  look left some of it unread.
- `Grace`: the child is being stopped. The observer reads on, and its answer
  can't stop the child again.

The sidecar measures on `Tick`, `Input` and `Exit`. A stack's once step
watches for a cancel on the first three.

An `InputWake` is an epoll instance with the FIFO's read end and a second
pidfd of the child, both edge-triggered. Level triggering would spin: a FIFO
whose writers have all closed stays readable. An edge announces new input
only, and never what a drain left behind, in the pipe or in the reader's own
buffer. So an observer that leaves input unread answers `Observed::More` and
is asked again without a wait. Every such round still makes the exit, stop and
deadline checks. The FIFO is registered before the spawn and never again,
since a new registration of a FIFO without a writer reports a hangup at once.
The wait is a `ppoll` on the epoll descriptor, because `epoll_wait` rounds its
timeout to milliseconds.

A round is a `Tick` if the tick was due when it began, and only such a round
moves the next tick on. Input that keeps arriving therefore can't hold off a
sample. Ticks a long round ran across are dropped.

Input that can't be waited for or read ends the child as `WaitFailed`. Reading
it on the ticks instead would give a wall of the old kind under the new
procedure's name. That includes a failed read in the exit's last look, but not
a FIFO whose bytes can't be counted there, which matches nothing. During a
grace the measurement is over: a failed wait falls back to timed ones, which
lose no record, and a failed read marks the capture incomplete. Once the owner
has seen the exit, only its own wait is used, so input wakes nothing.

After the observer the supervisor weighs, in this order: a stop marker, a
stop request, the child's own exit, the deadline. A marker or a deadline is
weighed against a fresh look at the child. So a leader still running past its
limit is overdue even with a marker queued. One found exited past its limit
ends at a marker if there is one, else with its own ending. A limit that
passes while a status is withheld bounds that wait and changes no ending.

The supervisor normally reaps the leader on exit and gives the pipes
2s to reach EOF. It leaves background children alone on a normal command
exit, since some commands intentionally start them. The Cargo environment
evaluator keeps the leader unreaped through pipe settling to detect inherited
writers before killing the group. Serve sends the group kill before reaping
its log-directed leader. Where a syscall filter disallows the exit-only wait,
both can find the leader reaped already and reach the group through its pidfd
alone.

A group kill brokkr can't confirm warns that processes may be left running
and leaves the child's own ending alone, whether the signal failed or the
host gave no way to send it. A signal refused before the reap is handled the
same way. Failing the command instead would make every command fail on a
host that filters these syscalls. `ChildHandle::kill_orphans` holds the rule
for both supervisors.

Both supervisors start their threads through `src/process/worker.rs`, which
returns a refused start as an error. If a reader cannot start, the
supervisor kills and reaps the child under the same bound and cancels any
reader already started. It reports the setup failure unless reaping itself
fails.

Capture readers distinguish EOF, a read or poll error, and cancellation.
After the settle period, the supervisor requests cancellation and waits
at most another 250 ms for readers to stop. It joins finished workers and
reports incomplete capture for a worker that has yet to return. A caller
that wants the stream shown replays the captured bytes afterwards.

The first observation of the exit reads the wall and then the boot clock, and
keeps the boot read's error when it fails, so the sidecar's end-read warning
can name the clock error. Nothing later moves either time, whichever ending is
chosen. The sidecar announces a marker ending after supervision returns. A
leader that had already exited when its marker was taken is reported beside
that ending (`SupervisedChild::own_exit`). The store keeps the marker alone.

A stopped child also has a measurement of its own, `StopSpan`. The drain that
matches the marker reads both clocks before it does anything else with the
record. `OpenCapture::finish` turns that into the span, or takes the exit's
pair whole when the exit was observed first, so both clocks end at one event.
It exists only when the final ending is the marker. The two boot reads fail
independently: neither loses the other's span or a wall. The marker's stamp is
not used, and could not be corrected into one. Producers' clocks are coarser
than the wake is late, a late origin can't be detected, and one stamp on the
boot clock can't be placed on the monotonic clock across a suspend.

A stop's grace reads the FIFO too. An instrumented child can write more than a
pipe holds while it unwinds, and would block until the SIGKILL. The grace is
checked between drains, so a child that never stops writing still ends on
time.

The sidecar supplies only the per-tick `/proc` sampler and the FIFO observer.
The sampler pins the unreaped child's procfs directory once, after checking
that procfs shows brokkr's own PID namespace. The sampler reads each tick
through the directory descriptor, walking its `task` directory for context
switches: `src/sidecar/switches.rs` keeps each thread ID's last reading so
the process totals survive thread exits, and a drop in either counter starts
a new thread under that ID. Thread start time is not read, which would
double the reads per thread and still not tell every reuse apart. A tick
after sample retention is spent reads nothing and marks the samples capped.
The lock-wait snapshot also pins process
directories and checks each stat row against the PID and start time from
its procfs snapshot, whose PID namespace can differ from brokkr's.
The capture reads its CPU tick rate through `process::clock_ticks_per_second`.
The bench store saves it once per child with the raw ticks.

A tick whose clock or metrics cannot be read is skipped, and the run log
counts the skipped samples. A tick drains the FIFO before it samples, so a
marker already waiting ends the child without a thread walk in its wall. A
stop marker SIGKILLs the child's process group.

## Child ownership

`OwnedChild` holds a spawned child for one supervising thread and is its only
reaper. `ChildHandle`, which it shares, is what a watchdog thread and the
shutdown handler may do to the same child: signal it. A new supervisor builds
on these two and keeps only its own policy.

The owner keeps apart facts that can hold without each other: the process has
exited, its status can be taken, and its status was taken. `poll` answers with
one of three phases:

- `Running`.
- `Exited`: the pidfd reported the exit, but no wait has found the status.
- `Ended`: `waitid` with `WNOWAIT` sees the status, or it was already taken.

A tracer can keep a child in `Exited`. Its pidfd stays readable then, so the
owner stops polling it and sleeps between looks. Where a syscall filter
refuses `WNOWAIT`, the first poll to find the exit takes nothing and the next
one uses a normal wait. The supervisor can still reach the group by number in
between. With no pidfd either, the normal wait is the first sign of the exit.

A child's number is safe to signal only while the child is unreaped.
`ChildHandle` prefers the group pidfd and falls back to the number under a
lock every reap takes. After the status was taken, or a wait returned
`ECHILD`, it sends nothing by number and only the pidfd reaches the group. The
handler can take no lock, so a gate holds its numeric sends off around each
wait. If the wait came back empty, the owner makes good a send that was
refused meanwhile. A child in brokkr's own group never gets a group signal.

After SIGKILL the owner uses only nonblocking waits, for up to 2s from the
first kill, whichever of the owner, the watchdog or the handler sent it. It
then reports an incomplete reap with the PID and does not try again. Linux can
accept SIGKILL while a process remains in uninterruptible sleep. The kernel
reparents any unreaped child when brokkr exits. An owner dropped by an unwind
kills and reaps its child under the same bound.

A failed wait is reported with its first error, even if cleanup then succeeds.
The owner kills the child if a fresh wait shows it is still there, or the rest
of its group through the pidfd if an earlier wait proved whose it is. If the
killed child can't be reaped, that failure is reported and the first one goes
to the run log.

Taking the status and cleaning up the group are separate steps. An owner whose
status a poll took still owes the group its kill, and an unwind pays it.

## Sidecar FIFO

The record grammar belongs to the `brokkr-marker-fifo` crate
(`crates/marker-fifo/`), the dependency-free codec producers share:
`WIRE_VERSION`, the limits (`LINE_MAX`, `CALL_ID_MAX`, `SEALING_NAME_MAX`),
`decode` for one framed line body, the canonical `encode`, single-write
`emit` and the frozen per-version corpora in `corpus`, whose fingerprints
its tests pin. `decode` keeps the legacy grammar verbatim; `encode` writes a
stricter subset and refuses any record that would not decode back. Only
`%!` extension lines may gain meaning in a later version (`brokkr man
measure`, "Wire version"). Clock and transport stay each producer's own.
A producer declares its clock in its report ("Producer reports").

`SidecarFifo::drain` frames lines and hands each body to `decode`: brokkr
keeps the framing, budgets, loss accounting and stop markers. Its per-line
limit, `max_fifo_line_bytes` in `MeasurementTunables`, is a defence in body
bytes; the codec's `LINE_MAX`, newline included, is the producer contract.
`drain_after_exit` and `drain_final` run the post-exit drains under their
byte budgets.

Only two drains can match a stop marker: the one a tick or an input wake
makes, and `drain_at_exit` on the one `Exit` wake. A match ends the drain, and
later ones read on. `SidecarFifo::watch_for` arms the `InputWake` before the
spawn and refuses the launch where it can't. A call without a stop marker has
none, so its records cost no wakeups. `drain_at_exit` is limited to the bytes `held` counted as the
supervisor turned to the exit: those queued in the pipe and those in the
reader's own buffer. The kernel gives no order between a leader's exit and a
descendant's write, and a record names no writer. So this count is the
earliest cutoff brokkr can apply, not the exit itself. `brokkr man measure`,
"Stop markers", states what that means for a run. Pumping and the last drain
keep records and match nothing.

The FIFO getter returns a native path. The runner sends its filesystem
bytes in the child environment, including any non-UTF-8 bytes.

A sidecar run is `supervise_sidecar`, which samples and drains until the
child ends and hands back an `OpenCapture`, then `OpenCapture::finish`,
which closes the capture into a `SidecarRunResult`. The child writes
stdout and stderr directly to spools. The runner reads their previews
after supervision. `OpenCapture` owns the FIFO from the child's end. A script-bench call pumps it while its borrow's
release waits; if the release fails, the capture closes without a last
drain and is marked as possibly missing records.

## Producer reports

`brokkr-marker-report` (`crates/marker-report/`) holds both ends of the
producers' report. brokkr's `Offer` is one page in a memfd sealed against
resizing. A producer's `Reporter` maps the same page. The counters are atomics,
so counting takes no lock, no allocation and no system call, and any process
that inherits the mapping counts into the same totals.

`SidecarFifo::create_at` makes the offer, and a capture without one goes on.
The locator beside the FIFO holds brokkr's PID and the descriptor, which the
producer reopens through `/proc/PID/fd`. That keeps `BROKKR_MARKER_FIFO` the
only attachment: no descriptor of the report has to be inherited. brokkr reuses descriptor numbers, so a copied or
stale locator can lead to a later capture's page. The page therefore holds
the name of its FIFO, and a producer refuses any other.

An attempt is counted before the write and its outcome after it. A writer
killed at any point leaves a stated outcome, an unresolved attempt or no
attempt, never a missing line counted as sent.

`OpenCapture::finish` reads the page once the call's borrow was released. A
process holding the mapping holds the borrow too, under the same cooperative
contract as a FIFO writer. After a failed release the totals may still move,
so they are unknown. `framed` is counted in `read_bounded_line` where the
newline is consumed, before anything classifies the line.

Lines carry no writer, so whole writes and framed lines are compared only as
bounds: `whole - framed` is the least that was lost, and `framed - whole -
unresolved` the least that nobody reported. Both can be zero while lines were
lost and others went unreported. No wording may call a capture complete.

The clock declaration is outside the FIFO for the same reason as the counts.
The producer hands the library a closure that makes one stamp, and the
library reads the boot clock before and after it. A producer with only
`Instant` can therefore be placed. The two readings bound the stamp's distance
from the samples' timeline. They say nothing about its origin: a monotonic
clock declared after a suspend is behind without having started late. The page
names brokkr's time namespace, and the library leaves out the readings of a
producer in another or an unknown one, whose boot clock can have an offset.

The page's magic and the locator's first line name the layout. Changing it
means a new magic for both, and a producer built against the old one then
finds no report.

## MeasurementTunables

`DEFAULT_MEASUREMENT_TUNABLES` in `src/sidecar.rs` assembles the measurement
defaults from the typed sidecar declarations and `SidecarCounts::RUN`.
A focused test or an alternate run copies the value and overrides fields:

- `sample_interval`: the sampling cadence, 100 ms
- `max_samples`, `max_markers`, `max_counters`: per-child retention
  ceilings
- `max_fifo_line_bytes`: bytes kept from one FIFO line

The aggregate budget across a script-bench run comes from
`SidecarCounts::RUN`, and `RunDocument::validate_sidecar_budget` checks it
before the runner publishes the run.

## Rendering

`sidecar::linear_percentile` computes `--stat` percentiles in exact hundredths
and rounds ties away from zero. The phase
summary and the phase comparison share `compute_phase_summary` in
`src/sidecar_fmt.rs`. It clamps the user and system CPU deltas to zero
independently before adding them, because a cumulative `/proc` counter can
read lower when the process exits between reads. Deltas saturate at the upper
bound of the rendered integer.
Each script-bench side uses its own child's stored tick rate. A missing
rate leaves its derived CPU core figures unknown. Script-bench provenance
reads the recorded wall from the selected child.

The prefixed console printers use the invocation's renderer.
See [Console output](output.md).

## Hotpath reports

A script-bench call marked `hotpath` gets its own report file in the
iteration's private `profile/` area. The call's borrow declares the file as
a write. The runner reads it once the borrow has drained and the iteration
owns cleanup. See "Hotpath reports" in `reference/bench-resources.md`.

`src/hotpath.rs` parses the report into its function and thread rows, and
`src/hotpath_fmt.rs` renders one report or the diff of two, counting the
sections and rows it had to skip as malformed.

## Control socket and guards

Every fresh hold binds an acquisition-named socket in `src/lock/service.rs`.
It serves stop and status requests. The runtime and fallback directories
follow the [lock layout](check-internals.md#the-lock-queue).

Every tracked-child window installs a `SigtermGuard` from `src/shutdown.rs`.
Guards nest, and the outermost installs and restores the handlers. `src/oom.rs`
writes `1000` to an ordinary child's `oom_score_adj` before exec. A failed
adjustment sends its errno over the launch marker pipe. The parent reports
the first adjustment failure per process and lets the launch proceed.
