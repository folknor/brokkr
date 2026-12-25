# Lock and guard defect hunt

Static reading only. I used the queue, kill and guard contracts in
`docs/commands/check.hygiene.md`, the command contract in
`docs/commands/lock-run.md` and the stop protocol in
`docs/commands/measure.md`. The cases below are reasoning traces and proposed
regression tests. I ran no commands against the lock or processes.

## 1. A hard stop from inside the workload can strand the global lock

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

## 2. Two unknown namespaces count as a match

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

## 3. Hard kill can report success after losing a descendant census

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

## 4. A failed group signal disappears if the leader fallback succeeds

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

## 5. A hangup after exec can still terminate the lock command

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

## 6. PATH lookup turns a found, non-executable command into exit 127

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

## 7. Lock run changes the command's first argument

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

## 8. The guard refuses ordinary information probes with known flags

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

## 9. Guard status can declare its own resolved candidate missing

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

## 10. Lock status loses distinct launches with identical labels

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

## Additional observations

- **Queue wait accounting.** `waiter_record` timestamps the waiter before
  `Ticket::join`, but `WaitClock` starts after the join. A stopped
  admission mutex owner can make the join retry indefinitely. After it
  resumes, a first-try win contributes zero history wait even if the
  published record's waiting time includes minutes of join retries.
  `LOCK_WAIT_MS` explicitly defines first-try wins this way, so this is a
  measurement discrepancy, not a FIFO violation. Use a common start
  event if the two figures are intended to agree.
- **A queue sweep can briefly revive a dead waiter in a listing.**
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
- **JSON inspection starts a full process sample.** `cmd_lock_json` needs
  only elapsed seconds from the socket. `request_status` still causes
  `service::write_status` to reread the holder records, encode the full
  extension and call `collector.kick()`. When due, that starts two procfs
  scans, including environment reads, even for a client that discards
  all process data. The collector rate limit bounds this cost. A small
  elapsed-time request would avoid adding that work to a measured holder
  when a dashboard polls JSON.
- **Two documentation conflicts.** The hygiene kill section promises
  exit 130 for a cancelled waiter. A cancelled `lock run` converts
  `DevError::Interrupted` to 125 in `NotStarted::from`, as its dedicated
  page promises. The hygiene guard section also says guards reached only
  by a lane's own build are unchecked, then says preflight checks them
  without a query. `target_platform::check_cargo_guards` is the explicit
  preflight path. Both general statements need qualification.
