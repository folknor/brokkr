# Output channels

When brokkr measures a project binary, the binary's output can go to a
spool, to the sidecar, or nowhere at all. Every measuring path is a script
bench (`brokkr man bench`), and the project binary itself never knows that it
is measured. "Stores" and "Console output" describe where output is kept and
shown, "Transport channels" is the reference map, and "Choosing a channel"
says which one to use.

## Stores

A script bench's runs go to the per-user bench store, each child's records
apart. `brokkr results` and `brokkr sidecar UUID` read them there.

Two gitignored databases per project hold the typed history from before
script benches, read-only (`brokkr man measure stored-history`):

- **`.brokkr/results.db`** holds one row per typed run: `command`,
  `elapsed_ms`, `commit`, `input`, and a `kv` column of the `key=value`
  metrics the run scraped from its child's stderr. Query it with
  `brokkr results`.
- **`.brokkr/sidecar.db`** holds those runs' `/proc` sample trajectories,
  phase markers and application counters. Query it with
  `brokkr sidecar UUID`.

Both live under the project root's `.brokkr/`, never a `--commit`
worktree's. `brokkr man measure sidecar` has the sidecar's sampling and
marker protocol.

Before commands such as `check`, a bench run or `clean` write project state,
brokkr tries to set up `.brokkr/.gitignore` with `*`. It preserves an existing
marker and continues with a warning if setup fails. The marker keeps new
state files out of `git status` and `git add -A`. Git still tracks files you
already committed.

Queries such as `wc`, `results`, `sidecar` and `crit --baselines` skip marker
setup, as do previews such as `clean --dry-run` and `bench --dry-run`.
If `.brokkr/results.db` contains legacy visual tables, `list`, `report` and
`visual-status` can import them into the subject's visual database.
`outline` can populate the per-user Node.js script cache.

## Console output

The prefixed printers (`[build]`, `[run]`, `[lock]`, `[strays]`, `[guard]`,
`[bench]`, `[sidecar]`, `[dry-run]`, ...) all go through one
renderer, which keeps a drawn status line intact. Commands such as `check`,
`test`, `brokkr bench` and `crit` also tee output to
`.brokkr/check-logs/KIND-MS.log`. See "Run log" in `brokkr man check` for
what the live log keeps when it reaches its byte limit.

Ordinary output sent to both the console and the log is written in the
same order to each. Worktree and toolchain details go to the console when
the run log is unavailable.

Diagnostic paths inside the project print relative to the invocation
directory. Diagnostics escape control characters, backslashes and invalid
UTF-8 bytes so a filename stays on one line.

Each prefix is padded to ten columns, and a tag of ten or more
(`[download]`) is followed by one space instead of being cut. The prefixes mean:

- **`[lock]`**: lock events
- **`[strays]`**: the stray-process reaps and `brokkr strays`
- **`[guard]`**: `brokkr guard`
- **`[dry-run]`**: a planned action under `--dry-run`

Lines go to stdout, with these exceptions on stderr:

- `[sidecar]` narration, so `brokkr sidecar ... | jq` stays clean
- the deliberately bounded `[warn]` bookkeeping paths, which attempt both
  logging and rendering; they use stderr so a final JSON summary remains the
  last stdout line
- the warning that a failed write closed the run log
- sidecar provenance errors and warnings
- the `wc` warning about unreadable files
- operator messages from commands that reserve stdout for data or a program,
  including `build`, `run`, `install --names`, `man`, `env`, `history`,
  `outline`, `results`, `sidecar` and `deps --json`

Some details, such as the reason for skipping a diagnostic with an unknown
severity, go only to an open run log. Non-fatal bookkeeping failures are
warnings.

JSON, query tables, outlines and other data output use stdout. Formatting
for operator prose doesn't touch data:

- Operator messages and the command-history listing use human-readable
  durations. Stored metrics keep their original units.
- A path inside the project prints relative to the directory brokkr was
  invoked from in operator lines and in the run log, whose header records
  that directory. Operator paths escape invalid UTF-8 bytes, control
  characters and backslashes. Diagnostic commands quote argv and their
  working directory for Bash or zsh.

Commands can replay captured output after the child exits. Focused tests
also show filtered child output live. See "Output" in `brokkr man test`.

## Transport channels

A running binary can hand data to brokkr two ways: its output streams, and
FIFO markers and counters.

### stdout and stderr

A script bench spools a child's stdout and stderr in full to the iteration
directory, and hands the script a bounded preview of each (`brokkr man
bench`). brokkr parses neither: a metric the child prints is the script's to
read and record.

Rows the typed history stored kept `key=value` pairs scraped from a child's
stderr. A field in one of brokkr's own namespaces (`meta.`, `env.`, `prev.`,
`threads.`, `sidecar.`, `provenance.`) was dropped there, and `elapsed_ms`
and `total_ms` were reserved timing names, so neither appears among a row's
counters. Rows stored before the field-name rule keep whatever keys the older
scrape gave them, prose-shaped ones included. A `--compare` against such a
row lists those as counters present on one side only.

### FIFO

FIFO markers and counters go through `BROKKR_MARKER_FIFO`. The target writes
one of these line formats, where `US` is microseconds on the boot clock
since the process brokkr spawned started (see "The clock" in `brokkr man
measure`):

- `US NAME`, a marker
- `US @NAME=VALUE`, a counter; the value must parse as `i64`
- `US %CALL_ID ...`, either of the above tagged with a call stream, which
  also has a call sink's sealing and terminal records

"Marker & counter rules" in `brokkr man measure` has the full rules, "The
clock" included. brokkr drains the FIFO into one arrival-ordered capture,
stored with the run. Any project binary can emit these by writing that line
format to the FIFO.

In pbfhogg, markers and counters go to the invocation's instrument sink. The
CLI opens the FIFO as that sink from `BROKKR_MARKER_FIFO`, and passes no sink
when the variable is absent (no sidecar attached).

## Choosing a channel

Pick the channel by where you want the metric to show up:

- **In `brokkr results`**: have the bench script record it from the child's
  output or an output file (`brokkr man bench`).
- **In `brokkr sidecar`**: emit an `@NAME=VALUE` counter to
  `BROKKR_MARKER_FIFO`. This works on every child a script bench measures,
  in timing, hotpath and alloc runs.
- **Only on your terminal**: print to stdout and run the binary with
  `brokkr run`.
