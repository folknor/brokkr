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
- `src/sidecar.rs`: the `/proc` sampler, `SidecarFifo` and
  `MeasurementTunables`.
- `crates/marker-fifo/`: the FIFO record codec and its frozen corpora.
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

The shared supervisor in `src/output/child.rs` uses pidfd exit notifications
between ticks. Without a usable pidfd it checks exit on timed wakes. It
handles stop markers, deadlines and interrupts and reports an `Ending`.
After SIGKILL, the supervisor uses only nonblocking reaps for up to 2s.
It reports `WaitFailed` with the PID when the kernel still hasn't released
the child. Linux can accept SIGKILL while a process remains in
uninterruptible sleep. The kernel reparents any unreaped child when
brokkr exits. The supervisor also reports signal delivery errors.

The supervisor normally reaps the leader on exit and gives the pipes
2s to reach EOF. It leaves background children alone on a normal command
exit, since some commands intentionally start them. The Cargo environment
evaluator keeps the leader unreaped through pipe settling to detect inherited
writers before killing the group. Serve sends the group kill before reaping
its log-directed leader. If a syscall filter disallows that exit-only wait,
the supervisor uses a normal reap and attempts group delivery through the
retained pidfd. The PID alone is safe only while the child is unreaped.

A group kill brokkr can't confirm warns that processes may be left running
and leaves the child's own ending alone, whether the signal failed or the
host gave no way to send it. A signal refused before the reap is handled the
same way. Failing the command instead would make every command fail on a
host that filters these syscalls. `kill_reaped_group` in
`src/process/child_wait.rs` holds the rule for this supervisor and for the
test runner.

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

At the end it reads the wall and then the boot clock in one observation, and
keeps the boot read's error when it fails, so the sidecar's end-read warning
can name the clock error. An exit wake fixes both times even if the FIFO
observer finds a stop marker on that wake. The sidecar announces a marker
ending after supervision returns.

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
counts the skipped samples. A stop marker SIGKILLs the child's process
group. The supervisor prefers the group pidfd and uses a group number
while the leader is still unreaped.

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

`SidecarFifo::drain` frames lines and hands each body to `decode`: brokkr
keeps the framing, budgets, loss accounting and stop markers. Its per-line
limit, `max_fifo_line_bytes` in `MeasurementTunables`, is a defence in body
bytes; the codec's `LINE_MAX`, newline included, is the producer contract.
`drain_after_exit` and `drain_final` run the post-exit drains under their
byte budgets.

The FIFO getter returns a native path. The runner sends its filesystem
bytes in the child environment, including any non-UTF-8 bytes.

A sidecar run is `supervise_sidecar`, which samples and drains until the
child ends and hands back an `OpenCapture`, then `OpenCapture::finish`,
which closes the capture into a `SidecarRunResult`. The child writes
stdout and stderr directly to spools. The runner reads their previews
after supervision. `OpenCapture` owns the FIFO from the child's end. A script-bench call pumps it while its borrow's
release waits; if the release fails, the capture closes without a last
drain and is marked as possibly missing records.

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

`--stat` percentiles come from `sidecar::linear_percentile`, which bench and
sidecar summaries share so they can't disagree on one sample set. The phase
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
