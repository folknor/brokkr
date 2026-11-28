# Measure harness

This file covers how brokkr's measurement plumbing is built: child capture,
the sidecar's moving parts, and the read-only typed history. Script benches
are the only measuring path; their runner is in `src/bench/runner/` and
`reference/bench-resources.md`. What a user sees and acts on is in
`docs/commands/measure.md` (`brokkr man measure`); this file names the types
and functions behind it. "Key files" maps the modules.

## Key files

The plumbing is spread over these modules:

- `src/output/child.rs`: the shared child supervisor.
- `src/sidecar.rs`: the `/proc` sampler, `SidecarFifo` and
  `MeasurementTunables`.
- `src/sidecar/namespace.rs`: FIFO naming.
- `src/sidecar_fmt.rs` and `src/sidecar_fmt/compare.rs`: `brokkr sidecar`
  rendering and `--compare`.
- `src/db/`: `ResultsDb` and `src/db/sidecar.rs`'s `SidecarDb`, the typed
  history's readers.
- `src/lock_service.rs`: the holder's control socket.
- `src/shutdown.rs`: `SigtermGuard`.
- `src/oom.rs`: the child's OOM-killer preference.

## Typed history

Typed reads open the source with SQLite's read-only flag. For an older
schema, `open_typed_read_only` uses SQLite's backup API to copy the
database into memory and runs the existing migrations there. Results v9
drops embedded sidecar tables on that copy. `ResultsDb::open_for_delete`
refuses pre-v9 files with embedded sidecar rows, including partial table
sets. The split store has no columns for the embedded summary metrics,
and the embedded writer kept the best-run index only in its console output.
For rows from before UUIDs, both paths derive the same IDs from the stored
run identity so a preview can select them for deletion.

`ResultsDb::insert`, `SidecarDb::store_session` and `SidecarDb::set_latest`
compile under `cfg(test)` to seed reader fixtures. A field only a fixture
writer reads carries `cfg_attr(not(test), allow(dead_code))`. Script benches
write through the bench store (`reference/bench-store.md`).

The results v25-to-v26 migration creates `library_documents`. Current
readers use the digests on the runs and leave any stored documents intact.
`brokkr env` still reports the space occupied by retained sidecar backups.

## Command history and visual schemas

Command-history and visual queries also apply schema upgrades on private
copies. On an older visual store, a pending import from `results.db` runs on
that copy with the schema upgrade. A writable visual open persists the
upgrade and any pending import. A query can still persist the initial import
into a new visual store or finish a pending import on a current schema.

## Child supervisor

The shared supervisor in `src/output/child.rs` waits on the child, through a
pidfd between ticks. It handles stop markers, deadlines and interrupts, and
drains stdout and stderr with a bounded settle period. It records one typed
ending before waiting for the drains: `Exited`, `Signalled`, `StopMarker`,
`Deadline`, `Interrupted` or `WaitFailed`. It runs every captured and
passthrough subprocess, and never replays a captured stream while the child
runs; a caller that wants the stream shown replays the captured bytes
afterwards.

The sidecar supplies only the per-tick `/proc` sampler and the FIFO observer.
A stop marker SIGKILLs the child's process group through
`process::signal_process_group`.

## Sidecar FIFO

`SidecarFifo::drain` parses the FIFO's line types: markers, counters, call
streams and sink ends. Its per-line limit, `max_fifo_line_bytes` in
`MeasurementTunables`, is a defence; the producer's 512-byte single-write
rule is the contract. `drain_after_exit` and `drain_final` run the
post-exit drains under their byte budgets.

A sidecar run is `supervise_sidecar`, which samples and drains until the
child ends and hands back an `OpenCapture`, then `OpenCapture::finish`,
which closes the capture into a `SidecarRunResult`. A script-bench call
pumps the open capture while its borrow's release waits.

## MeasurementTunables

`MeasurementTunables` in `src/sidecar.rs` holds the measurement defaults, and
`DEFAULT_MEASUREMENT_TUNABLES` the values. A focused test or an alternate run
copies the value and overrides fields:

- `sample_interval`: the sampling cadence, 100 ms
- `max_samples`, `max_markers`, `max_counters`: capture budgets across every
  run of one measurement
- `max_fifo_line_bytes`: bytes kept from one FIFO line

## Rendering

`--stat` percentiles come from `sidecar::linear_percentile`, which bench and
sidecar summaries share so they can't disagree on one sample set. The phase
summary and the phase comparison share `compute_phase_summary` in
`src/sidecar_fmt.rs`. It clamps the user and system CPU deltas to zero
independently before adding them, because a cumulative `/proc` counter can
read lower when the process exits between reads. Deltas saturate at the upper
bound of the rendered integer.

Typed sidecar views validate an explicit run index against the session
count before printing provenance. The header uses session metadata and
shows a sample span only for a single selected run with a positive span.
Script-bench provenance reads the recorded wall from the selected child.

The prefixed console printers live in `src/output/console.rs` and share one
renderer (see `reference/output.md`).

## Hotpath reports

The script-bench runner gives every launch a hotpath report name of its own,
declares it to the launch's reservation where there is one, and removes it
after the launch.

## Control socket and guards

Every fresh hold binds `~/.brokkr/lock/ACQUISITION_ID.sock` in
`src/lock_service.rs`, which serves `stop` and status requests. Every
tracked-child window installs a `SigtermGuard` from `src/shutdown.rs`; guards
nest, and the outermost installs and restores the handlers. `src/oom.rs`
writes `1000` to the child's `oom_score_adj` before exec, ignoring errors.
