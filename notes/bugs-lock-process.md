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

## PRC-001 - A hard stop from inside the workload can strand the global lock

Reported from: lock-guard.

**High.** Hard kill promises to stop the holder and its subtree. The process
doing the stopping can be in that subtree. The most direct case is a
`lock run` whose command is itself a same-scope brokkr hard kill. A script
running a hard kill during a locked job has the same problem. Kill is an
unlocked command, so the descendant refusal in `acquire_at_with` never runs.

In `src/output/child.rs`, `run_lock_command` makes the command a group
leader and registers it. Take the ordinary schedule where registration has
completed by the time the child reads the holder. In `src/lock_cmd.rs`,
`claim_stop` and `preflight_recorded` can both succeed. A pidfd for the
caller itself is valid. Then `hard_kill_signal` does the following in order.

1. Stop the holder with SIGSTOP and confirm it is stopped.
2. Kill the registered group, or its leader on the single-process fallback.
   Either delivery kills the caller.
3. Only after those deliveries and the descendant sweeps, kill the holder.
   This step is never reached.

Even an unregistered caller can die in `shutdown::signal_descendants`.
The caller exclusion in `kill_leaderless_groups` comes too late. Closing
the caller's termination permit on death releases the byte lock but does
nothing to resume the stopped holder. Its flock remains held and its
control service cannot run. Other projects can queue indefinitely.

Detect the caller in the selected tree and target groups before freezing
anything. Refuse a stop that cannot survive its own delivery, or have an
independent supervisor complete it. A preflight test should inject the
caller as both a recorded group leader and a deeper descendant, and verify
that no plan can stop the holder and then destroy its executor first.

## PRC-002 - Two unknown namespaces count as a match

Reported from: lock-guard.

**High.** The direct stop contract requires matching PID and time
namespaces. The process table shown by lock also promises to suppress PIDs
that have no verified meaning for the reader.

`ProcNamespaces::current` in `src/process/facts.rs` independently maps
metadata failures on the two namespace links to absent values. A restricted
procfs can still supply the boot ID and self stat. `ProcessScope::current`
in `src/lock/schema.rs` writes both absent values as empty fields in a
current schema record. Its reader restores both as `None`.
`ProcessScope::shares_namespace` delegates to `src/process/mod.rs`'s
`shares_namespaces`, where `(None, None) => true` once the reader has a
complete local scope and its own procfs. The comment calls this a legacy
case, but the helper has no schema information. Losing both readings gives
more authority than losing just one.

This immediately exposes foreign PID numbers in `waiter_pid` and can
enable the PID column in `print_holder_status`. More seriously,
`stop_holder` and the direct fallback in `kill_graceful` can proceed.
Boot ID plus PID plus start ticks do reduce the risk. They cannot resolve
two processes on the same boot in different PID namespaces with the same
local number and start tick. In that case `preflight_holder` pins the
reader's local process, while the OFD claim proves the real acquisition
is active. Those checks can both succeed for different processes.

Require positive namespace equality for current lock records before
exposing PIDs or opening direct targets. Keep socket stops available.
Round-trip a current record with both fields empty and a known start and
boot, and check all three outcomes against a complete reader scope.

## PRC-003 - Hard kill can report success after losing a descendant census

Reported from: lock-guard, process-output.

**High.** Hygiene says a child missing from the record is found by the
walk while it remains beneath brokkr. A failed stop is supposed to make
kill exit 1. There is a silent failure path even for a pinned, stopped
holder.

`ProcTable::from_entries` in `src/process/table.rs` saves unexpected read
and enumeration failures in `incomplete` and returns the partial table.
`shutdown::descendants` discards that evidence. If the holder row is
missing or mismatched it returns a successful empty vector. If an
intermediate parent row is missing, its entire branch drops out of the
parent walk. The two pidfd checks in `pinned_descendants` can establish
that the holder was alive throughout, yet `hard_kill_census` receives no
error. Separately, `signal_descendants` treats `Delivery::Unverified` like
an exit even when a previously visible process just became unreadable.

For example, let the holder have a registered command and an unregistered
grandchild in a separate group. If the initial walk loses the root stat
to an I/O error, killing the registered command reparents the grandchild.
Neither later walk finds it. Its group was never added to the initial
leader list. The final holder signal can succeed and kill can exit 0 with
the grandchild running. A persistent error is unnecessary.

Return coverage information alongside identities. In particular, loss of
the root while the pinned holder remains live is a failed census. Preserve
usable rows and continue cleanup, but surface unresolved coverage and
distinguish a proven exit from an unverifiable retained target. Test with
an injected first-pass root error, successful later reads and reparenting.
Keep the watchdog's best-effort counting policy separate from kill's exit
verdict.

From process-output:

**High.** The kill contract counts a refused or failed signal as a failure and distinguishes an exited generation from one whose identity cannot be established.

`process::kill_verified` returns `Delivery::Unverified` when either stat check in `VerifiedProcess::open` fails. `shutdown::signal_descendants` folds this into the same empty arm as `Delivery::Exited`. The callback in `lock_cmd::hard_kill_descendants` therefore never hears about it. An unrecorded, non-group-leading descendant can be seen in the retained census, reparent when its parent dies, and have a transient stat read failure at delivery. It then misses the fresh tree walks and need not belong to any swept group. All reported deliveries can succeed and the command can exit zero while that process is still alive.

There is a second loss at census time. `shutdown::descendants` ignores `ProcTable::incomplete()` and returns an empty success even if the live pinned root's own row was unreadable. `hard_kill_census` only records an error on `Err`. Missing the root this way invalidates the entire walk. An unrelated unreadable row alone need not invalidate every verified target.

Preserve the verification error and use `generation` to exempt a proven departure. Carry an incomplete census separately from the usable rows. Test a retained target with an unreadable stat and a still-present generation, a departed target, and a live root with an unreadable row. The watchdog can retain its own best-effort reporting policy.

## PRC-004 - A failed group signal disappears if the leader fallback succeeds

Reported from: lock-guard.

**Medium.** Hygiene promises each failed signal attempt once in the final
report. `src/process/pidfd.rs` distinguishes an unsupported group operation
and a vanished group from a real delivery error. In `src/lock_cmd.rs`,
`kill_recorded_target` retains only the successful group case. All other
results become a single-process send, and only that second result reaches
`report_kill_delivery`.

If the group operation returns an error such as EPERM while signalling the
leader succeeds, the report contains a successful PID delivery and no
group error. The later member scans cannot reconstruct that error. They
can also skip a reparented member whose environment cannot be read.
The command can exit 0. Preserve actual group errors alongside the
fallback result and continue the sweeps. Test an injected group error
followed by a successful PID send, and separately test the supported
fallback for `GroupDelivery::Unavailable`.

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

## PRC-006 - PATH lookup turns a found, non-executable command into exit 127

Reported from: lock-guard.

**Medium.** Both the CLI help and the exit table distinguish 126 for a
command found but not executable from 127 for a missing command.
`lookup_executable` in `src/process/spawn.rs` collects rejected candidates
but returns only a string when no candidate passes. `run_under` in
`src/lock_run.rs` maps every such error to `EXIT_NOT_FOUND`.

With one regular file named `task` on PATH and no execute bit, lookup
reports it was found but not runnable and returns 127. Naming that same
file by a path containing a slash reaches the exec error branch, where its
existing metadata yields 126. The difference matters to scripts selecting
a fallback on 127. Keep searching past unusable candidates, but retain a
typed refusal if the search exhausts. Cover missing, non-executable only,
and an unusable candidate followed by a runnable one.

## PRC-007 - Lock run changes the command's first argument

Reported from: lock-guard.

**Medium.** The lock-run page says everything after the separator is passed
unchanged. `run_under` resolves the user's command word to an absolute
path, then uses the original word only as a supervision label.
`Exact::of` in `src/process/spawn.rs` puts the resolved program in both
the exec path and the first argv slot. A native program inspecting
`argv[0]` receives an absolute pathname for both a bare name and a
relative path such as `./task`. Programs that select a mode or locate
resources using their invocation spelling can observe this.

Carry the original command word separately through the exact launch,
leaving the resolved path as the exec target. Test the constructed argv
for both spellings with a native command. A shebang script would obscure
this distinction because the kernel builds the interpreter's argv.

## PRC-008 - The guard refuses ordinary information probes with known flags

Reported from: lock-guard.

**Medium.** Hygiene says pure compiler-information queries are always
admitted and explains the cost of a cached refusal. In
`src/bin/rustc_guard/main.rs`, a probe shaped like
`- --crate-name ___ --print=cfg -O` reaches `classify_direct`'s short
option branch. It accepts only `VALUE_LETTERS`. The operand-free
optimization flag makes the entire invocation a compile. The same happens
with `-g`, or with `--remap-path-prefix=/work=.` in the long option
branch. These are known options in `crates/rustc-args/src/lib.rs`.
They can be supplied by the user's rustflags on the print query. The
leading stdin marker prevents the nested-wrapper retry.

With a healthy active hold, no capability and no override, this reaches
the ordinary refusal path even though the requested early print requires
no compilation. An external Cargo can cache that failure. The diagnostic
about cache poisoning only explains the failure once it has happened.
Add explicit safe probe spellings with their actual arities to the
admission policy and exercise both direct and nested batteries. Keep the
existing conservative treatment of unknown flags, mutable response files
and print modes that need compilation.

## PRC-009 - Guard status can declare its own resolved candidate missing

Reported from: lock-guard.

**Medium.** Bare guard promises to identify the candidate Cargo selects
and handshake that file. With a home setting of
`build.rustc-wrapper = "brokkr-rustc-guard"` and a working executable on
PATH outside the current directory, `report_effective_wrappers` uses
`RoutedWrapper::route` and can find and handshake it. Then
`classify_wrapper` recognizes the basename as a brokkr guard and
`report_configured_guard` checks `PathBuf::from(wrapper).exists()` in
the current directory. It warns that invocations selecting the enrolled
guard will fail. Both messages can appear in one report.

For a relative setting containing a slash there is a third anchor.
`stale_warning` and the configured handshake use `/` as their working
directory, while `ToolSource::program` anchors a config value at the
config directory's parent. The check can therefore report a working
enrollment as stale. Resolve the home setting with its own source and
the appropriate environment, retaining the distinction between enrollment
and an effective override. Reuse that resolved candidate for the
existence check and handshake. Test from a directory containing neither
the bare executable nor the relative config target.

## PRC-010 - Lock status loses distinct launches with identical labels

Reported from: lock-guard.

**Low.** Hygiene says the LAUNCHED column appears for multiple top-level
launches. `Observed::launch` allocates distinct sequence numbers, but
`collector::describe` reduces each to display text. Two direct children
started outside activities both become `launched directly`. Two under
the same step can likewise get identical labels. `report::render_sample`
counts distinct label strings, so both cases suppress the entire column.
Conversely, a direct process and a reparented descendant with the same
token can have different labels and appear to be multiple launches.

Carry the cohort number alongside the display label and decide column
visibility from distinct cohorts. Cover equal labels with different
sequences and different labels with one sequence. The existing test
changes the display label, which misses the distinction.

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

## PRC-012 - A queue sweep can briefly revive a dead waiter in a listing

Reported from: lock-guard.

**A queue sweep can briefly revive a dead waiter in a listing.**
`queue::sweep_record` obtains an exclusive flock on an abandoned
queued or cancelled file before checking its inode and unlinking it.
During that window `live_file` sees a conflicting exclusive flock and
treats it as the waiter. A concurrent listing can show a dead command,
and admission can defer to it. If the sweeper is suspended there, the
false listing lasts until it resumes, even though the heartbeat grace
eventually lets admission pass. A separate ownership byte for the
publisher, or a cleanup protocol that never impersonates a published
waiter, would separate these states. Test with a suspended sweep
between the exclusive probe and unlink.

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

## PRC-015 - Automatic stray cleanup can select the wrong build

Reported from: process-output.

**High.** The Strays section of `docs/commands/check.hygiene.md` limits automatic cleanup to positive blocking evidence in the command's build directories. For a worktree it specifically names the isolated target. The build section of `docs/commands/run.md` makes the same promise.

There are two opposite errors in the same decision.

- For a command invoked inside a slot, `stray::reap_after_lock` returns immediately on `worktree::in_slot(root) == Ok(true)`. The comment explains that placement is verified later. There is no second call with the verified directory. A Cargo already holding the slot's directory lock can block the build indefinitely even when the link verifies.
- For a historical-only run invoked from the original checkout, `main_parts/dispatch.rs::run` hands the invocation's build root to lock acquisition. The fresh-hold hook in `lock/hold_protocol.rs` runs before dispatch even computes `historical`. With ordinary placement, `reap_after_lock` selects the whole live `target`. Both the build-script test in `ReapScope::includes` and the lock test in `has_scoped_lock` accept any descendant path. A Cargo holding `target/debug/.cargo-lock`, or a build script in a different slot under `target/brokkr-worktrees`, qualifies while the request builds only slot A. Those directory locks are independent. The reverse also happens for an ordinary live build with a blocker only in a slot.

The existing target-scope test excludes a sibling called `target-other`. It misses independent targets nested under the selected prefix. Move directory-based selection to the point where actual destinations are known, before the first build that uses each. Keep the compile-lease drain separate. Test live, slot A and slot B as three independent destinations, including an invocation starting inside A.

## PRC-016 - Manual stray cleanup can kill current hold work after reparenting

Reported from: process-output.

**High.** Hygiene promises to spare work owned by a verified holder. Its Processes section describes the launch cohort precisely because ownership can survive loss of a parent.

In `src/stray.rs`, local `current_ownership` retains only the holder PID. `classify` protects a process whose parent chain reaches that PID. Neither this pass, the refreshed classification in `kill`, nor `signal` checks the acquisition in `BROKKR_EXEC`. Consider a program under a live hold that starts a helper which starts Cargo and exits. The program stays up waiting for the result by some other channel. Cargo now has a complete chain to a subreaper or init outside the hold. Its unchanged cohort can still identify it in the lock listing. The manual host scope accepts the same-user Cargo executable without requiring a conflicting lock. Both ownership checks can agree on the same live holder and still select its Cargo. A pidfd proves the selected process is the one addressed, which does nothing to correct that selection.

Carry the verified acquisition through selection and delivery. Exclude its known carriers and owned subtrees, including during descendant expansion. Test a stable holder, a reparented Cargo with its cohort and an otherwise identical unrelated Cargo. The problem requires neither PID reuse nor a lock handoff.

## PRC-017 - A census can attach an unrelated process to a shutdown target

Reported from: process-output.

**High, requires PID reuse during a scan.** `ProcTable` explicitly promises only per-row coherence. `ProcTable::descendants` nevertheless joins a child's saved PPID to any row with that number. The watchdog and hard stop both use this walk via `shutdown::descendants`.

Read child C while its parent is P outside the holder's tree. P exits and is reaped, C is adopted elsewhere, and the number P is reused by a new descendant of the holder before the census reads P. The table now has the chain holder -> new P -> C. The new P may have started many ticks after C. Nothing in the walk checks this impossible edge. Pinning the holder on both sides of the walk in `lock_cmd::pinned_descendants` succeeds. C itself never changed generation, so the pidfd checks also succeed. The retained walk deliberately continues to target C even if a fresh census has corrected the edge.

At minimum reject edges with a later parent start, as `stray::parent_of` already does. Revalidate ambiguous links against pinned parents before admitting them to the retained set. Test a synthetic table with root start 10, child start 20 and putative intermediate parent start 30. Preserve legitimate same-tick forks without treating tick equality as proof of ancestry.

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

## PRC-020 - Failure to start a pipe reader abandons the child

Reported from: process-output.

**High under resource pressure.** The supervisor in `reference/measure-harness.md` owns waiting, bounded cleanup and reporting incomplete capture. `output/child.rs::start_drains` takes the pipes from an already spawned child. `drain_stamped` uses infallible-looking `std::thread::spawn`, which panics on OS thread creation failure. A task limit can allow the child and first reader but refuse the second.

At that point the first reader's join handle is dropped without setting its cancellation flag. Dropping Rust's Child neither terminates nor waits for it. A plain child such as a script-check shell has no required parent-death setup. A silent process can continue, and a surviving writer can keep the detached reader polling if the panic is caught. `DrainIssue::ReaderPanicked` handles a panic inside an existing worker only.

Give the spawned child a cleanup owner before attempting any worker setup. Use fallible worker creation, cancel and settle any successfully started readers, and route setup failures through the same owned termination and bounded wait as other failed supervision. Test refusal of worker one and worker two separately.

## PRC-021 - The waitid fallback loses group cleanup without reporting it

Reported from: process-output.

**High for restricted hosts.** Project commands and `lock run` promise cleanup of remaining group members on normal leader exit. The supervisor reference describes a retained pidfd fallback if the host rejects WNOWAIT.

In `supervise_child_with_stdout`, a policy error on `leader_exited` clears `keep_group_leader` and uses `try_wait`. Once reaped, the only cleanup is conditional on an open group fd. If opening it failed, there is no attempt, with only an earlier log-only detail. If it opened but the group flag is unsupported, `signal_reaped_group` maps both `GroupDelivery::Unavailable` and `Gone` to `Ok(false)`. `child_wait::report_signal` reports only errors. Thus a successful leader and a surviving same-group worker can yield a clean success with no indication that group cleanup was impossible. This also affects the Cargo environment evaluator. A filter rejecting waitid and pidfd_open suffices for the first case.

Keep unsupported delivery distinct from proven absence. For a contract requiring group cleanup, use an exit observer that preserves ownership or report the inability to perform cleanup. Never substitute a numeric send after reap. Cover both missing-fd and unavailable-flag outcomes with a successful leader.

## PRC-022 - The run log misses the sole final diagnostic

Reported from: process-output.

**Medium.** The run-log section of `docs/commands/check.md` promises the lines printed after opening, with error retention priority. Project commands also promise a completion record. Dispatch owns a local `RunLog`. Its Drop closes the session log as `main_parts/dispatch.rs::run` returns, including on `?`. Only subsequently does `main_parts/bootstrap.rs::run_cli` form the verdict, record history and call `ProcessVerdict::finish`. That is where a pending error gets its first print.

For example, the log activates before `drain_compile_leases`. A drain timeout propagates through acquisition and dispatch, closes the log, and prints the timeout only afterwards. A configured project command dying by signal similarly propagates a Subprocess error through `passthrough` and `finish_run` with no normal completion line. The log can contain the invocation and no explanation of how it ended. Already-rendered reports do not have this problem.

Retain the log through final verdict rendering. Separate rendering from process exit so cleanup still runs. Check that a pending error appears once in both destinations, an already printed error stays single, and a command forwarding a numeric status remains silent.

## PRC-023 - Credential handling differs across three representations of one invocation

Reported from: process-output, storage-fs.

**Medium.** `process/inflight.rs::command_line` explicitly claims credential redaction. It joins NUL-separated argv into prose before calling `history::redact_secret_text`. A single argument containing spaces loses its boundary. For the synthetic argv `["tool", "--token", "first second"]`, the text flag pass consumes only `first`, leaving `second` in the watchdog listing. The header regex is anchored to the beginning of a line, so a header argument after a program name can also evade it. The structured argv redactor knows these forms.

Two related exposures are worth flagging separately. `run_log::open_run_log_with` joins raw `startup::cli_argv()` into the log header. That accessor validates UTF-8 only. A forwarded `--token` value is stored literally even though the history row redacts it. `process/spawn.rs::launch_label` takes three raw arguments and `lock/observe.rs::launch` only clips and sanitizes them. The launch label can repeat a value hidden in other diagnostic commands. The docs explicitly promise redaction for history and diagnostic commands. I found no equally explicit guarantee for the entire log header or lock display, so those two are policy inconsistencies.

Redact while argument boundaries are available, then quote, join and clip the redacted words. Retain text redaction for embedded prose. Test multiword arguments, headers, an empty argument and a value containing LF. Keep execution argv unchanged.

From storage-fs:

`src/run_log.rs` writes `startup::cli_argv().join(" ")` to the log header. Startup validates UTF-8 only. A logged run with a forwarded credential flag can leave its value there even when history correctly redacts it. The history and results promises concern their own records, so this is a separate retention observation. Apply the shared argv rule before rendering the header and retain argument boundaries.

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
