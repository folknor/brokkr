# Measure harness

This file covers brokkr's child capture, sidecar sampling and typed history.
Script benches are the only measuring path. Their runner is in
`src/bench/runner/` and its resource contract is in
`reference/bench-resources.md`. For command usage, see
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
- `src/db/`: `ResultsDb` and `src/db/sidecar.rs`'s `SidecarDb`, the typed
  history's readers.
- `src/lock/service.rs`: the holder's control socket.
- `src/shutdown.rs`: `SigtermGuard`.
- `src/oom.rs`: the child's OOM-killer preference.

## Typed history

Typed reads hold read-only snapshots of both files for the query. The
first file stays pinned while brokkr pins the second. SQLite must acquire
exclusive locks on every changed file before it can commit a deletion.
A reader that can't acquire a consistent snapshot reports the SQLite
error. A typed comparison reads both commits and their children in the
same snapshot. It reads both candidate sets before applying the pair
limit. Typed UUID lookup counts each chunk and merges its newest rows
before loading children, retaining the overall newest rows and exact count.

For older schemas, `src/db/store.rs` uses SQLite's backup API to copy
the pinned database into memory and runs the migrations there. Results v9
drops embedded sidecar tables on that copy. Forced invalidation refuses
pre-v9 files with embedded sidecar rows, including partial table sets.
The split store has no columns for the embedded summary metrics, and
the embedded writer kept the best-run index only in its console output.
For rows from before UUIDs, both paths derive the same IDs from the stored
run identity so a preview can select them for deletion. Migration steps
that collect rows do so before rewriting those rows on the same connection.
This keeps the traversal stable for one-time local schema upgrades.

Forced invalidation checks both database names before recovery or deletion.
It requires a real project state directory and single-link regular database
files. This catches existing aliases into another checkout. SQLite opens
by pathname, so the operator must keep the state directory and its database
and journal names stable during the operation.

Forced invalidation upgrades existing files in place before deleting rows.
It uses one on-disk connection, attaches the second file when present
and requires DELETE journaling with FULL synchronization on both. SQLite's
super-journal makes the whole selection one durable commit across both
files. Readers refuse a hot journal that needs recovery. A forced
invalidation can let SQLite recover it before opening the preview again.

The results schema cascades deletions through its foreign keys. The writer
also deletes direct children whose historical tables lack a cascading
edge. Sidecar has no parent foreign keys and historical files can hold
partial sessions. Adding foreign keys would rebuild every sample, so
the delete discovers sidecar tables by their shared UUID key and includes
the latest alias. The count includes one session for an identity with
records but no iteration summaries.

`ResultsDb::insert`, `SidecarDb::store_session` and `SidecarDb::set_latest`
compile under `cfg(test)` to seed reader and deletion fixtures. Bootstrap
captures argv for script-bench provenance. The typed arm-key normalizer and
its positional-boundary check compile for fixtures, while results migrations
retain the historical key transforms. Script benches write through the bench
store (`reference/bench-store.md`).

Before results v24 drops `runs.extra`, `preserve_malformed_distributions`
checks whether a millisecond-only distribution matches the v3 zero fallback.
When the source JSON proves the substitution, it replaces the distribution
with the five source fields in `run_kv` under `distribution.legacy_json`, if
that key is free. A file that already dropped the source keeps its
distribution, because a stored zero can be a rounded wall.

The v2-to-v3 import decodes `runs.extra` and `runs.metadata` independently,
so a malformed value does not discard a readable sibling. Before v24 drops
those columns, it imports the summary and thread rows of threads-only
reports from the source JSON. Existing summary keys and thread rows take
precedence. Files that have passed v24 have no source for missing records.

The results v25-to-v26 migration creates `library_documents`. Current
readers use the digests on the runs and leave any stored documents intact.
`brokkr env` reports the space occupied by retained sidecar backups.

## SQLite store lifecycle

The `brokkr-sqlite` crate (`crates/sqlite/`) owns the connection policy,
checked journal modes and migration transactions for the CLI and results
server. The existing-file
open returns absence only when the path is missing. Inspection and SQLite
errors propagate to the caller. Each store has an application ID and
recognizes its historical schema by table and column signatures.
Writable migration records the application ID and version in the same
transaction. A failed rollback is reported with the error that caused it.

Command-history and visual queries upgrade older schemas on private
copies. Visual queries also import legacy rows there, even when the
destination is missing or already on the current schema. Only a writable
visual command persists the import. A bench warns if it can't read the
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

Capture readers distinguish EOF, a read or poll error, and cancellation.
After the settle period, the supervisor requests cancellation and waits
at most another 250 ms for readers to stop. It joins finished workers and
reports incomplete capture for a worker that has yet to return. A caller
that wants the stream shown replays the captured bytes afterwards.

At the end it reads the wall and then the boot clock in one observation, and
keeps the boot read's error when it fails, so the sidecar's end-read warning
can name the clock error.

The sidecar supplies only the per-tick `/proc` sampler and the FIFO observer.
The sampler pins the unreaped child's procfs directory once, after checking
that procfs shows brokkr's own PID namespace. The sampler reads each tick
through the directory descriptor. The lock-wait snapshot also pins process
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
rate leaves its derived CPU core figures unknown. Typed history lacks a
source rate and retains the local-rate estimate when available.

Typed sidecar views validate an explicit run index against the session
count before printing provenance. The header uses session metadata and
shows a sample span only for a single selected run with a positive span.
The header reads that run's ordered samples even for `--markers`, using
the same sample query as the views that consume the samples.
The sample span and the per-child run-log summary use the shared operator
duration renderer. Script-bench provenance reads the recorded wall from the
selected child.

Typed provenance checks the recorded binary path automatically so ordinary
inspection warns when the current binary differs from the captured one.
The check pins the resolved inode and verifies that it is a regular file
before opening it for reading. The query stops waiting at the deadline and
the worker checks it between filesystem operations. A syscall already in
progress can finish later.

Typed `--run all` capture-loss warnings read flagged indices from
`sidecar_summary` independently of `sidecar_meta.total_runs`. An invalid
stored index contributes to one session-wide warning.

Metadata and evidence queries that identify a run decode its stored index
as an unsigned integer. An index outside the supported range makes that
query return a database error.

The prefixed console printers use the invocation's renderer.
See [Console output](output.md).

## Hotpath reports

A script-bench call marked `hotpath` gets its own report file in the
iteration's private `profile/` area. The call's borrow declares the file as
a write. The runner reads it once the borrow has drained and the iteration
owns cleanup. See "Hotpath reports" in `reference/bench-resources.md`.

The typed reader loads a stored `threads.*` summary even when the report has
no function or thread rows. Typed function diffs still require function or
thread rows on each side.

## Control socket and guards

Every fresh hold binds an acquisition-named socket in `src/lock/service.rs`.
It serves stop and status requests. The runtime and fallback directories
follow the [lock layout](check-internals.md#the-lock-queue).

Every tracked-child window installs a `SigtermGuard` from `src/shutdown.rs`.
Guards nest, and the outermost installs and restores the handlers. `src/oom.rs`
writes `1000` to an ordinary child's `oom_score_adj` before exec. A failed
adjustment sends its errno over the launch marker pipe. The parent reports
the first adjustment failure per process and lets the launch proceed.
