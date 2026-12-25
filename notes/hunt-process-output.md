# Process and output defect hunt

Static review only. The examples below are input cases and execution traces inferred from the code. I ran no brokkr or Cargo commands, sent no signals and changed no implementation. The suggested regression checks can use synthetic process tables, injected wait and delivery results, fake readers and in-memory output sinks.

## 1. Automatic stray cleanup can select the wrong build

**High.** The Strays section of `docs/commands/check.hygiene.md` limits automatic cleanup to positive blocking evidence in the command's build directories. For a worktree it specifically names the isolated target. The build section of `docs/commands/run.md` makes the same promise.

There are two opposite errors in the same decision.

- For a command invoked inside a slot, `stray::reap_after_lock` returns immediately on `worktree::in_slot(root) == Ok(true)`. The comment explains that placement is verified later. There is no second call with the verified directory. A Cargo already holding the slot's directory lock can block the build indefinitely even when the link verifies.
- For a historical-only run invoked from the original checkout, `main_parts/dispatch.rs::run` hands the invocation's build root to lock acquisition. The fresh-hold hook in `lock/hold_protocol.rs` runs before dispatch even computes `historical`. With ordinary placement, `reap_after_lock` selects the whole live `target`. Both the build-script test in `ReapScope::includes` and the lock test in `has_scoped_lock` accept any descendant path. A Cargo holding `target/debug/.cargo-lock`, or a build script in a different slot under `target/brokkr-worktrees`, qualifies while the request builds only slot A. Those directory locks are independent. The reverse also happens for an ordinary live build with a blocker only in a slot.

The existing target-scope test excludes a sibling called `target-other`. It misses independent targets nested under the selected prefix. Move directory-based selection to the point where actual destinations are known, before the first build that uses each. Keep the compile-lease drain separate. Test live, slot A and slot B as three independent destinations, including an invocation starting inside A.

## 2. Manual stray cleanup can kill current hold work after reparenting

**High.** Hygiene promises to spare work owned by a verified holder. Its Processes section describes the launch cohort precisely because ownership can survive loss of a parent.

In `src/stray.rs`, local `current_ownership` retains only the holder PID. `classify` protects a process whose parent chain reaches that PID. Neither this pass, the refreshed classification in `kill`, nor `signal` checks the acquisition in `BROKKR_EXEC`. Consider a program under a live hold that starts a helper which starts Cargo and exits. The program stays up waiting for the result by some other channel. Cargo now has a complete chain to a subreaper or init outside the hold. Its unchanged cohort can still identify it in the lock listing. The manual host scope accepts the same-user Cargo executable without requiring a conflicting lock. Both ownership checks can agree on the same live holder and still select its Cargo. A pidfd proves the selected process is the one addressed, which does nothing to correct that selection.

Carry the verified acquisition through selection and delivery. Exclude its known carriers and owned subtrees, including during descendant expansion. Test a stable holder, a reparented Cargo with its cohort and an otherwise identical unrelated Cargo. The problem requires neither PID reuse nor a lock handoff.

## 3. A census can attach an unrelated process to a shutdown target

**High, requires PID reuse during a scan.** `ProcTable` explicitly promises only per-row coherence. `ProcTable::descendants` nevertheless joins a child's saved PPID to any row with that number. The watchdog and hard stop both use this walk via `shutdown::descendants`.

Read child C while its parent is P outside the holder's tree. P exits and is reaped, C is adopted elsewhere, and the number P is reused by a new descendant of the holder before the census reads P. The table now has the chain holder -> new P -> C. The new P may have started many ticks after C. Nothing in the walk checks this impossible edge. Pinning the holder on both sides of the walk in `lock_cmd::pinned_descendants` succeeds. C itself never changed generation, so the pidfd checks also succeed. The retained walk deliberately continues to target C even if a fresh census has corrected the edge.

At minimum reject edges with a later parent start, as `stray::parent_of` already does. Revalidate ambiguous links against pinned parents before admitting them to the retained set. Test a synthetic table with root start 10, child start 20 and putative intermediate parent start 30. Preserve legitimate same-tick forks without treating tick equality as proof of ancestry.

## 4. Hard stop silently drops a known descendant on verification failure

**High.** The kill contract counts a refused or failed signal as a failure and distinguishes an exited generation from one whose identity cannot be established.

`process::kill_verified` returns `Delivery::Unverified` when either stat check in `VerifiedProcess::open` fails. `shutdown::signal_descendants` folds this into the same empty arm as `Delivery::Exited`. The callback in `lock_cmd::hard_kill_descendants` therefore never hears about it. An unrecorded, non-group-leading descendant can be seen in the retained census, reparent when its parent dies, and have a transient stat read failure at delivery. It then misses the fresh tree walks and need not belong to any swept group. All reported deliveries can succeed and the command can exit zero while that process is still alive.

There is a second loss at census time. `shutdown::descendants` ignores `ProcTable::incomplete()` and returns an empty success even if the live pinned root's own row was unreadable. `hard_kill_census` only records an error on `Err`. Missing the root this way invalidates the entire walk. An unrelated unreadable row alone need not invalidate every verified target.

Preserve the verification error and use `generation` to exempt a proven departure. Carry an incomplete census separately from the usable rows. Test a retained target with an unreadable stat and a still-present generation, a departed target, and a live root with an unreadable row. The watchdog can retain its own best-effort reporting policy.

## 5. The test signal handler can use a group number after reap

**High impact, narrow race.** `process::pidfd::ProcessGroup` requires the caller to establish that the number still names the owned group. The fallback in `shutdown::kill_registered_groups` explicitly acknowledges that it cannot do so. This path applies when pidfd opening fails, group delivery is unsupported or a filter rejects the syscall.

The handler on one thread can load the registration and pause. On another thread `test_runner/leader.rs::try_reap` reaps the last member and publishes the reaped state under its mutex. Dropping `GroupReaper` unlinks the node and waits for readers, keeping the allocation alive. The number has already become reusable. A handler resuming after reuse calls `kill_numeric_in_handler` without consulting the lifecycle mutex. The reader count protects memory and descriptors only. Even checking a reaped flag immediately before delivery would leave the same race.

Move numeric delivery to an owner that serializes it with reap, or observe exit without reaping, withdraw the registration and drain pre-existing readers before releasing the number. Model a suspended reader across unregister and require the numeric lifetime to cover its last possible use.

## 6. Inherited child auto-reaping breaks the supervisor's ownership assumption

**High impact under an unusual parent disposition.** The ownership contract on `pidfd::open_own`, the numeric stop paths and the exit-status contract for `run` and `lock run` all depend on an unreaped child remaining waitable. A launcher with SIGCHLD explicitly ignored can pass that disposition through exec on Linux. I found no reset in startup or the signal controller. This differs from the ordinary default disposition.

A short-lived child can then disappear before the first wait, yielding ECHILD instead of its exit status. More seriously, `supervise_child_with_stdout` opens an own pidfd before any successful wait. `forward_stop` runs before the first poll, and a marker without grace can go straight to `kill_and_reap`. Even a successful nonblocking observation of a running child does not keep its number allocated after auto-reap. The special caution about inherited auto-reap in `finish_wait_failure` comes too late for those paths.

Establish a waitable SIGCHLD disposition once at startup for processes that supervise children, before spawning or starting workers. Fail explicitly if that invariant cannot be established. Include the detached supervisor in the review. A fake wait backend can exercise loss of ownership before the first poll and between observation and cleanup.

## 7. Failure to start a pipe reader abandons the child

**High under resource pressure.** The supervisor in `reference/measure-harness.md` owns waiting, bounded cleanup and reporting incomplete capture. `output/child.rs::start_drains` takes the pipes from an already spawned child. `drain_stamped` uses infallible-looking `std::thread::spawn`, which panics on OS thread creation failure. A task limit can allow the child and first reader but refuse the second.

At that point the first reader's join handle is dropped without setting its cancellation flag. Dropping Rust's Child neither terminates nor waits for it. A plain child such as a script-check shell has no required parent-death setup. A silent process can continue, and a surviving writer can keep the detached reader polling if the panic is caught. `DrainIssue::ReaderPanicked` handles a panic inside an existing worker only.

Give the spawned child a cleanup owner before attempting any worker setup. Use fallible worker creation, cancel and settle any successfully started readers, and route setup failures through the same owned termination and bounded wait as other failed supervision. Test refusal of worker one and worker two separately.

## 8. The waitid fallback loses group cleanup without reporting it

**High for restricted hosts.** Project commands and `lock run` promise cleanup of remaining group members on normal leader exit. The supervisor reference describes a retained pidfd fallback if the host rejects WNOWAIT.

In `supervise_child_with_stdout`, a policy error on `leader_exited` clears `keep_group_leader` and uses `try_wait`. Once reaped, the only cleanup is conditional on an open group fd. If opening it failed, there is no attempt, with only an earlier log-only detail. If it opened but the group flag is unsupported, `signal_reaped_group` maps both `GroupDelivery::Unavailable` and `Gone` to `Ok(false)`. `child_wait::report_signal` reports only errors. Thus a successful leader and a surviving same-group worker can yield a clean success with no indication that group cleanup was impossible. This also affects the Cargo environment evaluator. A filter rejecting waitid and pidfd_open suffices for the first case.

Keep unsupported delivery distinct from proven absence. For a contract requiring group cleanup, use an exit observer that preserves ownership or report the inability to perform cleanup. Never substitute a numeric send after reap. Cover both missing-fd and unavailable-flag outcomes with a successful leader.

## 9. Stop-marker narration can delay the stop and corrupt the measured wall

**High for measurements.** The bench contract says a matching marker stops the group and the deadline bounds a live child. The child supervisor's module contract says a pidfd exit wake timestamps the exit. Both are affected by the same observer ordering.

`sidecar::supervise_sidecar` drains a match, then synchronously calls `console.sidecar_msg` before returning the marker to the supervisor. This takes the renderer, appends to the log and writes stderr. A blocked stderr pipe can park the only thread that will enforce the marker, deadline and cooperative stop. Even a temporary stall can carry a live child across the deadline. The supervisor calls `expired()` after the narration and can return Deadline for a marker already matched in time.

If the pidfd has already reported exit, `wait_for_tick` has saved a paired `RunEnd`. On `Wake::Exit` a queued marker still wins, but the marker branch discards that saved time and takes `RunEnd::now(start)` after the observer and cleanup. The elapsed wall and boot interval now include the blocked print and post-exit work. The ordinary exit branch correctly uses the saved observation.

Return the match immediately, decide and act on it before narration, and retain the exit observation independently of the reason selected for the ending. Test a delayed observer on an exit wake and a matched marker with a stalled console. The stop decision should have no dependency on renderer progress.

## 10. The run log misses the sole final diagnostic

**Medium.** The run-log section of `docs/commands/check.md` promises the lines printed after opening, with error retention priority. Project commands also promise a completion record. Dispatch owns a local `RunLog`. Its Drop closes the session log as `main_parts/dispatch.rs::run` returns, including on `?`. Only subsequently does `main_parts/bootstrap.rs::run_cli` form the verdict, record history and call `ProcessVerdict::finish`. That is where a pending error gets its first print.

For example, the log activates before `drain_compile_leases`. A drain timeout propagates through acquisition and dispatch, closes the log, and prints the timeout only afterwards. A configured project command dying by signal similarly propagates a Subprocess error through `passthrough` and `finish_run` with no normal completion line. The log can contain the invocation and no explanation of how it ended. Already-rendered reports do not have this problem.

Retain the log through final verdict rendering. Separate rendering from process exit so cleanup still runs. Check that a pending error appears once in both destinations, an already printed error stays single, and a command forwarding a numeric status remains silent.

## 11. Credential handling differs across three representations of one invocation

**Medium.** `process/inflight.rs::command_line` explicitly claims credential redaction. It joins NUL-separated argv into prose before calling `history::redact_secret_text`. A single argument containing spaces loses its boundary. For the synthetic argv `["tool", "--token", "first second"]`, the text flag pass consumes only `first`, leaving `second` in the watchdog listing. The header regex is anchored to the beginning of a line, so a header argument after a program name can also evade it. The structured argv redactor knows these forms.

Two related exposures are worth flagging separately. `run_log::open_run_log_with` joins raw `startup::cli_argv()` into the log header. That accessor validates UTF-8 only. A forwarded `--token` value is stored literally even though the history row redacts it. `process/spawn.rs::launch_label` takes three raw arguments and `lock/observe.rs::launch` only clips and sanitizes them. The launch label can repeat a value hidden in other diagnostic commands. The docs explicitly promise redaction for history and diagnostic commands. I found no equally explicit guarantee for the entire log header or lock display, so those two are policy inconsistencies.

Redact while argument boundaries are available, then quote, join and clip the redacted words. Retain text redaction for embedded prose. Test multiword arguments, headers, an empty argument and a value containing LF. Keep execution argv unchanged.

## 12. Executable path errors lose bytes and can split a diagnostic

**Medium.** `reference/output.md` requires native operator paths to remain renderable relative to the invocation or absolute for storage, with controls, backslashes and invalid bytes escaped. `spawn_command`, `spawn_exact`, `run_captured_full_env` and `run_passthrough_full_env` convert the program to lossy text. `DevError::Spawn`, Wait and Subprocess interpolate that string directly. An absolute snapshot path under a directory with a newline splits the error across lines. Two different invalid bytes become indistinguishable. A later `with_absolute_paths` cannot recover the bytes or change the mode of an already formatted label.

The embedded helper's `die` also writes its detail bytes directly to stderr for failed chdir, plan and executable paths. For instance, a missing runner whose configured path contains LF emits an extra unframed line. The target's inherited output is outside brokkr's formatting contract. These are brokkr's own diagnostics.

Keep native program locations separate from free-form display labels through the error boundary. Give the no-std helper a bounded escaping writer for native details. Exercise a failed spawn, a wait error and a helper setup refusal using the same unusual path.

## 13. A terminal status can leave permanent fragments

**Medium.** The check status contract promises one transient line cleared before persistent output and at exit. `ConsoleSession::show_status` takes 100 Unicode scalar values including the tag, regardless of terminal width. `render` clears one physical row with CR and EL. On an 80-column terminal, a 95-character ASCII status from `check_cmd/isolate.rs` with a long test name wraps. Clearing the second row leaves the first behind on every refresh. Wide characters can cause the same problem even on a 100-column terminal. Embedded controls also reach the status verbatim.

Use the actual terminal width, already queried for tables by `message_columns`, and bound the whole status by display cells after making controls printable. Test narrow terminals, wide characters and a resize. The table helper also counts scalar values, so its alignment has the same width limitation.

## 14. Focused test presentation changes retained line bytes

**Medium.** The console reference says focused lines keep their bytes and gain LF. The console's own comment explicitly includes trailing CR. The live and repeat interfaces accept only strings. In `test_runner/procgroup.rs::drain_stderr`, a CR before LF is popped and invalid UTF-8 is replaced before the forwarder gets the line. The stdout presentation code in `test_runner/libtest_json.rs` also converts ordinary lines lossily. `test_cmd/display.rs` buffers strings, so replay and the tee cannot recover the original bytes even when a line survives every filter.

For a direct harness emitting bytes `61 ff 0d 0a` on stderr, the capture buffer retains the original sequence while presentation yields `61 ef bf bd 0a`. Keep a text view for framing decisions and a byte slice for forwarding retained lines. Test both streams, live and repeated, separately from intentionally discarded harness framing.

## 15. One compiler diagnostic can occupy several output lines

**Low.** The Diagnostic lines section of the check docs promises one line per ordinary diagnostic. `cargo_json::project_diagnostic` retains the decoded message string. `Diagnostic::format_as` interpolates it unchanged and `check_cmd/diagnostics.rs` adds a single sweep tag and trailing newline. A compiler message containing an escaped newline in JSON, such as a multiline compile_error message, becomes multiple physical lines with only the first carrying the severity and location. Prefix framing later cannot restore that association.

Normalize line breaks at the one-line presentation boundary while retaining the original structured message for identity and full reports. Test an ordinary two-line message with a site and sweep tag. Leave the explicitly multiline pre-build report alone.

## Additional implementation observations

- The cached helper comparison in `launch/helper.rs::install_at` reads the entire existing regular file into a vector before checking equality, even when its metadata length already disproves a match. A large damaged or sparse cache entry with mode 0755 can exhaust memory instead of being replaced. Check length first and bound the comparison to the embedded size plus one byte.
- The helper's `probe` checks every write but ignores the result of closing the record and exits zero. The record grammar accepts any complete prefix ending after the identity or an environment assignment. A delayed write failure reported only on close is discarded, and a shortened record ending on a field boundary has no completeness check. Check the close result and include a required terminal field or count for the probe environment. This is a partial-I/O concern, separate from the executable digest verification.
- `output/child.rs::collect_captured` calls `verdict` for every captured command solely to recognize interruption and wait failure. For an ordinary nonzero exit or signal it creates an owned lossy copy of all retained stderr and immediately discards that error. The caller still owns the original bytes and often formats them again. This is avoidable work on a failure path with a 128 MiB Cargo stream allowance. Match the two relevant endings directly.
- The test-runner lifecycle mutex and the ordinary supervisor's waitid protocol solve related ownership problems differently. The most useful structural change would be a single owner for child identity, waitability, group-delivery capability, pipe-worker startup and terminal observation. Keep command policy separate. A successful wait, a complete capture, a verified group cleanup and a chosen measurement ending are independent facts. Collapsing them into one exit verdict is what lets several failures above disappear.
