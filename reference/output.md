# Console output

This page is the contract for operator output: the lines brokkr prints about
what it is doing, as opposed to the data a command produces. The console
channel and its streams come first, then shutdown warnings, data output,
durations, byte counts, paths and cargo diagnostic levels.

## Console channel

`src/output.rs` exposes the console channel and the child supervisor, and
operator messages use the console printers. The channel owns:

- prefix framing
- run-log teeing
- clearing and redrawing the terminal status line

Startup creates one `ConsoleSession` for the CLI or detached serve
supervisor. Synchronous producers borrow the session.
Workers and cleanup guards can clone the handle to retain the same renderer
and run log. Independently constructed sessions own separate state.

Use `ConsoleSession::result_msg` for result narration and `detail` for lines
that belong only in an open run log. The printers submit typed events with
the console stream and log retention priority. The session frames each
message once for its destinations. Status events also update the calling
thread's lock activity. Focused test lines keep their bytes and gain a
final LF.

`ConsoleSession::capture_errors` defers errors for that session on the
calling thread. Nested captures route each error to the innermost capture
for its session. The first `[cargo_env]` failure applies to the whole
invocation, so `error_now` sends it straight to the console and run log.

`ConsoleSession::report_error` keeps the diagnostic text and records whether
it reached the renderer. `report_errors` retains the lines of a
multi-part report in order. A `DevError::ReportedDiagnostic` uses the
retained evidence when capture deferred the report. Command and check
verdicts skip a second print once the renderer accepts the report.
Renderer writes remain best-effort.

A `DevError::Diagnostic` supplies the first print of an operational failure.
A failed captured Cargo build submits its headline, compiler diagnostics
and stderr as one report. A script bench stores the headline as its
build failure reason.
A command that closes with its own summary prints it and returns an
explicit exit status. Criterion runs Cargo with inherited streams, so
Cargo and the harness own that output and brokkr uses the child outcome
for its verdict.

Dispatch owns one typed log reservation for the command. The fresh hold
that receives it opens and prunes logs under the flock. Directory work
runs before the console attaches the file, outside both output mutexes.
The log stays open past dispatch and its cleanup, including any watchdog
join. `ProcessVerdict::render` prints the final diagnostic and closes it, so
an error first printed at the end of the command reaches the log too.

The console session keeps stream reservation and status state under the
renderer mutex. Output sent to both sinks holds the renderer while it
appends to the log, then writes to the stream. Log-only detail takes the
log mutex alone. `detail_or_console` attempts the append once and
renders a console line if the log is absent or the write fails.

`VisualConsole` renders litehtml and sluggrs progress under their project
tags and gives item failure diagnostics error priority in an open run log.
The visual store keeps the diagnostic with its run and item so `report`
can render it through the same channel.

## Streams

Operator messages default to stdout. Sidecar query provenance, including its
errors and warnings, goes to stderr so query data on stdout stays parseable.
The `wc` warning about unreadable files also goes to stderr.

The command catalogue specifies which commands reserve stdout for data or
a program's inherited output. Startup applies that policy after parsing
and before reporting project detection warnings or taking a lock.
Reservation sends console messages to stderr, disables the status line
and leaves stdout available for the report or program.

`-C DIR` is announced with `ConsoleSession::directory_msg` on stderr. The line
comes before the command is parsed, so no stream policy applies yet. It names
the directory and promises nothing about later hints: `kill` and the stack
listing print commands that belong to other checkouts.

The detached serve supervisor reserves stdout for readiness notifications
as soon as startup recognises its private entry point. It sends its own
notices to stderr, including errors in the entry path or flock descriptor.
A child with inherited streams controls where it writes.

## Shutdown warnings

Late bookkeeping warnings use `ConsoleSession::warn_forced` on stderr, so
a final JSON trailer on stdout stays intact. Shutdown warnings and errors try the log
and the renderer with bounded mutex waits rather than waiting indefinitely.
File and stream I/O can still block after the mutex is taken. The check
watchdog runs its output on workers, so a blocked write can be lost when the
backstop exits.

When one of those mutexes is busy:

- a busy run log is skipped
- a busy renderer is bypassed with a direct stderr write for `warn_forced`,
  so the warning still reaches you
- `error_forced` skips a busy renderer

This exception is for shutdown and finalization, not routine narration.

When a run log write fails, brokkr closes the log and warns once on
stderr. A writer that holds the renderer prints the warning itself. A
log-only writer never touches the console, since the engine thread that
runs tests must not wait on it: the warning goes out with the next console
line or status, or when the log closes.

## Data output

Data output keeps its format. Clippy denies `print_stdout` and
`print_stderr`, with function-scoped exceptions for data and subprocess
protocols. Textlint rejects hand-written operator prefixes, warning tags
and direct `stdout()` or `stderr()` calls outside the console and
standalone executable adapters. The prefix check also scans intermediate
strings for padded tags.

`build`, `env`, `history`, `check-history`, `outline`, `results`, `deps`
(text and JSON), the `wc` table and `lock --json` fail if a data write or
flush fails, including on a broken pipe. The `wc` table prints a file name as
it is, or quoted when it holds a control character or invalid UTF-8, so each
file takes one row. `man` treats a broken pipe as successful completion for
readers such as pagers that may close early. `lock --live` does too, since
its reader decides when it ends. It polls stdout for a hangup while it waits,
so it doesn't outlive a reader on a quiet host. The guard's handshake and decision fixtures use stdout and
exit 2 on a failed write or flush. Guard diagnostics use one best-effort
stderr writer.

Focused test forwarders send displayed lines through the renderer without
a prefix. Live output and repeat replay keep each line on the child's
stream and tee it to the run log. The repeat buffer keeps the order in
which the two presentation workers recorded lines. Each worker keeps its
own stream order.

## Durations

Operator elapsed durations use `output::format_duration`, which prints:

- milliseconds below one second
- rounded tenths of a second until rounding reaches one minute
- whole minutes and seconds below one hour
- hours and minutes above that

At `59.95s`, rounding reaches one minute and brokkr prints `1m00s`.
`format_duration_ms` adapts stored millisecond counts for the history
listing, its lock-wait annotation and the invalidation preview. History
detail keeps its integer millisecond fields. Numeric measurement fields and
the positive-integer frontmatter duration grammar keep their own formats.
`measure::ProfiledMode::print_note` emits the allocation-profile caveats.

## Byte counts

Compact byte counts use binary units with a one-letter suffix, and the
renderer follows from what the figure claims:

- **Measured size**: `output::format_bytes` rounds to the nearest figure. It
  prints one decimal below 100 units and whole units above, so 1.9 GiB is
  `1.9G` and 146 GiB is `146G`. A count that rounds to 1024 units moves to the
  next unit.
- **Lower bound**: `output::format_at_least_bytes` prints the whole phrase,
  `at least 1.9G`, and rounds down. Use it when part of a tree could not be
  read.
- **Free share**: `disk_gate::percent` cuts the percentage to a tenth. The
  floors are whole percentages, so the printed share is below a floor exactly
  when the decision says it is.

Decisions compare exact bytes, never a printed figure. Byte figures beside a
free share round to the nearest, because no floor is stated in bytes. The
lock report, memory figures and sidecar columns keep their own units.

## Paths

Operator lines name a location with `output::path`, never `Path::display`. A
path inside the project tree prints relative to the invocation directory
(`.brokkr/...`, or `../.brokkr/...` when `brokkr.toml` sits one level up).
Absolute paths outside the project and paths already supplied relative keep
their spelling. The renderer escapes invalid UTF-8 bytes as `\xNN` and
escapes control characters and backslashes. Standalone results-server and
rustc-guard diagnostics share the renderer and keep the supplied spelling
because those executables have no project anchor.

An executable in a diagnostic goes through `output::program`. It escapes the
same way, and leaves a name with no `/` bare in every mode, since that name
was looked up on `PATH`. `error::Program` keeps the executable's bytes in a
`DevError` until the message is rendered. The launch helper has no allocator
and escapes its own details, a control character byte by byte.

Textlint checks production Rust code throughout `src/` for calls to
`display`. Use a `display-contract` comment on a call that must preserve
a data or argument format or whose receiver formats a non-path value.
Use the path renderer for native locations even when the source type is
`OsStr`. The independent bench store keeps its file spelling in its
open and migration errors so it can report failures without a console
dependency.

The decision is lexical over path components:

- containment is by spelling
- a remainder with `..` stays absolute
- a leading `-` or `~` gains `./`

The printers never rewrite rendered text. A tagged line can have captured
child output or opaque values that only look like paths, so the caller that
holds a `Path` it means as a location is the one that asks. Argv, stored
values, JSON and other data keep the absolute spelling.

`DevError` text is operator text and uses `output::path`. Where an error's
text becomes a stored value, brokkr renders it inside
`output::with_absolute_paths`, which renders from the invocation directory
when the input is relative and the directory is known. The thread's prior
mode is restored on return or unwind. Stored error text includes a
script-bench run's failure reason and the unreadable reason of a capture or
a stderr tail. A new store of error text must do the same.

`DevError::io_at` keeps the action, native path and original I/O error
together until rendering. `DevError::io_during` does the same for actions
without a file, such as reading the boot clock. At low-level interfaces,
brokkr uses `io::Result` for syscall operations whose callers classify
failures by kind. The caller that knows the operation and resource
attaches that context before returning the error to the command.
For regular-file probes, a failed procfs reopen has the outer kind
`Other` so it cannot read as a missing input. The source chain retains
the syscall error. SQLite errors also keep their result code and
source so callers such as the history recorder can classify them directly.
The check audit shares Git inventory and path probe failures across its
selectors. Reusing the original error preserves the source chain and keeps
the path available for rendering.
The child supervisor distinguishes wait failures from spawn failures. A
failed wait keeps its operation, child PID and original cause. Bench and serve
records use the rendered reason, and older sidecar rows still decode as text.

The anchor is fixed from the startup working directory and detected project
root. `-C DIR` moves the process before that directory is captured, so it is
`DIR` for the anchor and for every other reader. Before the anchor is fixed,
paths keep the spelling they were given unless absolute mode resolves them
against the process cwd. Run-log headers use the startup
working directory and the validated public CLI argv. That argv never has the
leading `-C` options, and neither do the lock record, history or bench
records: with the working directory beside it, a relative `DIR` would name
the wrong place.

## Command lines

The check phases and focused test harnesses render diagnostic commands
with `output::CommandLine`. It quotes each argument and the working
directory for Bash or zsh. The runner determines the libtest protocol
options before rendering. A parallel binary's Cargo reproduction comes
from the lane's selection.

`failing_command` in `src/check_cmd/report.rs` decides where a failed
command's line goes. While a check's report is open, the line goes to the run
log with an error's retention, and the screen gets what names the failure
instead. If the log didn't take the line, or under `--commands`, the screen
gets it whole. `brokkr test`, `brokkr clippy` and a `--script` selection open no
report, so they keep the full line at the same call sites.

The history argv redactor replaces recognized credentials. Direct test
invocations, harness listings and check phase commands can append a shell
comment with the names of explicit environment overrides. A fixture
variant can also name removals. The renderer accepts names only because
sweep config and build scripts can pass credentials under arbitrary names.

## Cargo diagnostic levels

brokkr treats an unknown cargo diagnostic level as a schema extension. It
skips such a diagnostic as a finding and records the level, stdout line
number and package ID when Cargo reports one through `ConsoleSession::detail`
in an open run log. Cargo's exit status still decides failure.
