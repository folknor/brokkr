# Defects in the lock, the rustc guard, processes and output

1. An entry is removed entirely when completely resolved. No historical record
   stays here.
2. Stable IDs never change and are never reused; removal leaves a gap.
3. An entry adjudicated against, verified incorrect, or whose outcome is that no
   action is taken owes comments at the code sites it names - and, where the
   claim touches a documented contract, the relevant `reference/` or `docs/`
   page - before the entry is removed, so the finding is not hunted again.
4. Once all findings are resolved, the file gets deleted.
5. Finding IDs are never written into the code or other documents. They are
   stable only until this document is drained; the next hunt writes new ones,
   and they are never deduplicated through git history. Carry the context
   inline instead.

These come from hunters who read the source and ran nothing. The examples are
cases derived from the code, not observed failures.

`notes/later.md` covers the wider terminal width and escaping policy.

## PRC-005 - A hangup after exec can still terminate the lock command

Reported from: lock-guard.

**Medium.** The lock-run contract absorbs SIGHUP once the command runs.
In `src/output/child.rs`, `run_lock_command` calls
`CommandSignals::before_launch`, then `spawn_exact`, then `launched`.
Only the last call sets `ABSORB_HANGUP` in `src/shutdown.rs`. The first
disables escalation only. In `src/process/spawn.rs` the child performs
`execve` while the parent is still in the spawn call. The parent also
processes the launch pipe before returning.

The child can already have printed its start marker while the parent is
descheduled. A terminal hangup delivered to the parent in this interval
sets the ordinary shutdown request. Setting the absorption flag later
leaves that request pending. The first supervisor poll then forwards
SIGTERM to the group, precisely the outcome the hangup rule excludes.

Make the transition coincide with the last launch admission decision.
For example, give hangup a separate pending state and have the child
commit launch against it through the shared gate. A deterministic test
can pause the parent after successful exec but before spawn returns and
model the hangup there. Also check the pre-admission cancellation case.

## PRC-011 - Queue wait accounting starts after the join

Reported from: lock-guard.

**Queue wait accounting.** `waiter_record` timestamps the waiter before
`Ticket::join`, but `WaitClock` starts after the join. A stopped
admission mutex owner can make the join retry indefinitely. After it
resumes, a first-try win contributes zero history wait even if the
published record's waiting time includes minutes of join retries.
`LOCK_WAIT_MS` explicitly defines first-try wins this way, so this is a
measurement discrepancy, not a FIFO violation. Use a common start
event if the two figures are intended to agree.

## PRC-013 - JSON lock inspection starts a full process sample

Reported from: lock-guard.

**JSON inspection starts a full process sample.** `cmd_lock_json` needs
only elapsed seconds from the socket. `request_status` still causes
`service::write_status` to reread the holder records, encode the full
extension and call `collector.kick()`. When due, that starts two procfs
scans, including environment reads, even for a client that discards
all process data. The collector rate limit bounds this cost. A small
elapsed-time request would avoid adding that work to a measured holder
when a dashboard polls JSON.

## PRC-014 - The hygiene page conflicts with lock run's exit status and the guard preflight

Reported from: lock-guard.

**Two documentation conflicts.** The hygiene kill section promises
exit 130 for a cancelled waiter. A cancelled `lock run` converts
`DevError::Interrupted` to 125 in `NotStarted::from`, as its dedicated
page promises. The hygiene guard section also says guards reached only
by a lane's own build are unchecked, then says preflight checks them
without a query. `target_platform::check_cargo_guards` is the explicit
preflight path. Both general statements need qualification.

## PRC-018 - The test signal handler can use a group number after reap

Reported from: process-output.

**High impact, narrow race.** `process::pidfd::ProcessGroup` requires the caller to establish that the number still names the owned group. The fallback in `shutdown::kill_registered_groups` explicitly acknowledges that it cannot do so. This path applies when pidfd opening fails, group delivery is unsupported or a filter rejects the syscall.

The handler on one thread can load the registration and pause. On another thread `test_runner/leader.rs::try_reap` reaps the last member and publishes the reaped state under its mutex. Dropping `GroupReaper` unlinks the node and waits for readers, keeping the allocation alive. The number has already become reusable. A handler resuming after reuse calls `kill_numeric_in_handler` without consulting the lifecycle mutex. The reader count protects memory and descriptors only. Even checking a reaped flag immediately before delivery would leave the same race.

Move numeric delivery to an owner that serializes it with reap, or observe exit without reaping, withdraw the registration and drain pre-existing readers before releasing the number. Model a suspended reader across unregister and require the numeric lifetime to cover its last possible use.

## PRC-019 - Inherited child auto-reaping breaks the supervisor's ownership assumption

Reported from: process-output.

**High impact under an unusual parent disposition.** The ownership contract on `pidfd::open_own`, the numeric stop paths and the exit-status contract for `run` and `lock run` all depend on an unreaped child remaining waitable. A launcher with SIGCHLD explicitly ignored can pass that disposition through exec on Linux. I found no reset in startup or the signal controller. This differs from the ordinary default disposition.

A short-lived child can then disappear before the first wait, yielding ECHILD instead of its exit status. More seriously, `supervise_child_with_stdout` opens an own pidfd before any successful wait. `forward_stop` runs before the first poll, and a marker without grace can go straight to `kill_and_reap`. Even a successful nonblocking observation of a running child does not keep its number allocated after auto-reap. The special caution about inherited auto-reap in `finish_wait_failure` comes too late for those paths.

Establish a waitable SIGCHLD disposition once at startup for processes that supervise children, before spawning or starting workers. Fail explicitly if that invariant cannot be established. Include the detached supervisor in the review. A fake wait backend can exercise loss of ownership before the first poll and between observation and cleanup.

## PRC-022 - The run log misses the sole final diagnostic

Reported from: process-output.

**Medium.** The run-log section of `docs/commands/check.md` promises the lines printed after opening, with error retention priority. Project commands also promise a completion record. Dispatch owns a local `RunLog`. Its Drop closes the session log as `main_parts/dispatch.rs::run` returns, including on `?`. Only subsequently does `main_parts/bootstrap.rs::run_cli` form the verdict, record history and call `ProcessVerdict::finish`. That is where a pending error gets its first print.

For example, the log activates before `drain_compile_leases`. A drain timeout propagates through acquisition and dispatch, closes the log, and prints the timeout only afterwards. A configured project command dying by signal similarly propagates a Subprocess error through `passthrough` and `finish_run` with no normal completion line. The log can contain the invocation and no explanation of how it ended. Already-rendered reports do not have this problem.

Retain the log through final verdict rendering. Separate rendering from process exit so cleanup still runs. Check that a pending error appears once in both destinations, an already printed error stays single, and a command forwarding a numeric status remains silent.

## PRC-024 - Executable path errors lose bytes and can split a diagnostic

Reported from: process-output.

**Medium.** `reference/output.md` requires native operator paths to remain renderable relative to the invocation or absolute for storage, with controls, backslashes and invalid bytes escaped. `spawn_command`, `spawn_exact`, `run_captured_full_env` and `run_passthrough_full_env` convert the program to lossy text. `DevError::Spawn`, Wait and Subprocess interpolate that string directly. An absolute snapshot path under a directory with a newline splits the error across lines. Two different invalid bytes become indistinguishable. A later `with_absolute_paths` cannot recover the bytes or change the mode of an already formatted label.

The embedded helper's `die` also writes its detail bytes directly to stderr for failed chdir, plan and executable paths. For instance, a missing runner whose configured path contains LF emits an extra unframed line. The target's inherited output is outside brokkr's formatting contract. These are brokkr's own diagnostics.

Keep native program locations separate from free-form display labels through the error boundary. Give the no-std helper a bounded escaping writer for native details. Exercise a failed spawn, a wait error and a helper setup refusal using the same unusual path.

## PRC-025 - A terminal status can leave permanent fragments

Reported from: process-output.

**Medium.** The check status contract promises one transient line cleared before persistent output and at exit. `ConsoleSession::show_status` takes 100 Unicode scalar values including the tag, regardless of terminal width. `render` clears one physical row with CR and EL. On an 80-column terminal, a 95-character ASCII status from `check_cmd/isolate.rs` with a long test name wraps. Clearing the second row leaves the first behind on every refresh. Wide characters can cause the same problem even on a 100-column terminal. Embedded controls also reach the status verbatim.

Use the actual terminal width, already queried for tables by `message_columns`, and bound the whole status by display cells after making controls printable. Test narrow terminals, wide characters and a resize. The table helper also counts scalar values, so its alignment has the same width limitation.

## PRC-026 - Focused test presentation changes retained line bytes

Reported from: process-output.

**Medium.** The console reference says focused lines keep their bytes and gain LF. The console's own comment explicitly includes trailing CR. The live and repeat interfaces accept only strings. In `test_runner/procgroup.rs::drain_stderr`, a CR before LF is popped and invalid UTF-8 is replaced before the forwarder gets the line. The stdout presentation code in `test_runner/libtest_json.rs` also converts ordinary lines lossily. `test_cmd/display.rs` buffers strings, so replay and the tee cannot recover the original bytes even when a line survives every filter.

For a direct harness emitting bytes `61 ff 0d 0a` on stderr, the capture buffer retains the original sequence while presentation yields `61 ef bf bd 0a`. Keep a text view for framing decisions and a byte slice for forwarding retained lines. Test both streams, live and repeated, separately from intentionally discarded harness framing.

## PRC-027 - One compiler diagnostic can occupy several output lines

Reported from: process-output.

**Low.** The Diagnostic lines section of the check docs promises one line per ordinary diagnostic. `cargo_json::project_diagnostic` retains the decoded message string. `Diagnostic::format_as` interpolates it unchanged and `check_cmd/diagnostics.rs` adds a single sweep tag and trailing newline. A compiler message containing an escaped newline in JSON, such as a multiline compile_error message, becomes multiple physical lines with only the first carrying the severity and location. Prefix framing later cannot restore that association.

Normalize line breaks at the one-line presentation boundary while retaining the original structured message for identity and full reports. Test an ordinary two-line message with a site and sweep tag. Leave the explicitly multiline pre-build report alone.

## PRC-028 - The cached helper comparison reads an unbounded file

Reported from: process-output.

The cached helper comparison in `launch/helper.rs::install_at` reads the entire existing regular file into a vector before checking equality, even when its metadata length already disproves a match. A large damaged or sparse cache entry with mode 0755 can exhaust memory instead of being replaced. Check length first and bound the comparison to the embedded size plus one byte.

## PRC-029 - The helper probe ignores a failed close and accepts a short record

Reported from: process-output.

The helper's `probe` checks every write but ignores the result of closing the record and exits zero. The record grammar accepts any complete prefix ending after the identity or an environment assignment. A delayed write failure reported only on close is discarded, and a shortened record ending on a field boundary has no completeness check. Check the close result and include a required terminal field or count for the probe environment. This is a partial-I/O concern, separate from the executable digest verification.

## PRC-030 - A failed capture copies its stderr to build an error it discards

Reported from: process-output.

`output/child.rs::collect_captured` calls `verdict` for every captured command solely to recognize interruption and wait failure. For an ordinary nonzero exit or signal it creates an owned lossy copy of all retained stderr and immediately discards that error. The caller still owns the original bytes and often formats them again. This is avoidable work on a failure path with a 128 MiB Cargo stream allowance. Match the two relevant endings directly.

## PRC-031 - Child lifecycle ownership is solved twice, in two different ways

Reported from: process-output.

The test-runner lifecycle mutex and the ordinary supervisor's waitid protocol solve related ownership problems differently. The most useful structural change would be a single owner for child identity, waitability, group-delivery capability, pipe-worker startup and terminal observation. Keep command policy separate. A successful wait, a complete capture, a verified group cleanup and a chosen measurement ending are independent facts. Collapsing them into one exit verdict is what lets several failures above disappear.
