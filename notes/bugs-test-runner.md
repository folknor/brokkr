# Defects in the test runner and brokkr test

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

## TST-001 - The shim can launch the wrong executable in a PID namespace

Reported from: test-runner.

`reference/check-internals.md` promises that Cargo launches brokkr itself
and that timeout snapshots describe verified processes. Both paths assume
that local PIDs are valid indices into the mounted procfs.

Run inside a child PID namespace with the ancestor's procfs still mounted.
For example, brokkr can see its own PID as 2 while the mount lists it as
9001. In `src/test_runner/harness_shim.rs`, `unavailable_on_host` checks
`/proc/self/exe` and probes a local pidfd. Both can succeed. `own_exe` then
hands Cargo `/proc/2/exe` and `bind_session` uses it for the rustdoc symlink.
That path belongs to the ancestor namespace's PID 2. The runner either fails
to launch or executes whatever accessible program that path names. Peer
authentication happens only if the program actually connects. The long-path
socket fallback makes the same assumption for `/proc/PID/fd`. Peer PIDs from
the socket and the Cargo PID are also compared against that mount's stat rows.

Independently, `LeaderHandle::with_pidfd` in `src/test_runner/leader.rs`
calls `evidence::ProcDir::open` with the local child ID. The collector pins
the wrong directory if the number exists there. `hung::evidence_lines`
trusts the direct root without checking start time. Even a direct focused
test can therefore leave a snapshot of an unrelated process and its tree.
The group signal path uses local kernel IDs and pidfds. This finding concerns
execution and evidence, not misdirected group signals.

Use the existing `process::procfs_is_own_namespace` check at shim eligibility
and the equivalent of `process::ProcDirectory::open_local` for the collector
root. Exercise a two-entry `NSpid` with a readable `/proc/self/exe`. Expect
the existing unavailable-shim policy and unavailable root evidence.

## TST-002 - A doc-only filter can become a Cargo flag and run unrelated tests

Reported from: test-runner.

`docs/commands/test.md` promises substring matching within the selected
package and a failing exit when no sweep matches. Consider a doc-only sweep,
a package with passing doctests and no name containing `--offline`, and
`brokkr test -p pkg --sweep docs -- --offline`. Clap's separator makes the
last token the positional name. `cli::validation::validate_test_name` accepts
it because it is nonblank.

`test_cmd/plan.rs::test_argv` places the name immediately after `--doc`,
before Cargo's separator, and skips the filter when copying the libtest
arguments. The command now contains `--doc --offline -- ...`. Cargo consumes
the option and rustdoc gets no name filter. `run_iteration` gives this run
`listed: None`. Passing doctests therefore produce PASS for the nonexistent
name. This also changes Cargo's behavior during the build.

The direct path has the same loss of type information. After matching,
`direct_libtest_args` hands the name to `LibtestArgs::from_argv`, which
classifies a leading dash as an option. A custom framework listing a name
such as `--exact-case` can reach this even under a normal filter `case` with
`--timeout`. Discovery comparison comes too late to constrain what ran.

Carry the filter as a positional value through construction. Use the
libtest end-of-options boundary for option-shaped names, including in the
arguments forwarded through Cargo. Verify that an unmatched option-shaped
name cannot run all doctests.

## TST-003 - A focused harness can report every selected test ignored and get PASS

Reported from: test-runner.

`docs/commands/test.md` says the command runs matches including ignored
tests and requires custom frameworks to account for the selection. The
runner already distinguishes a start followed by `ignored` from execution
in `TestTracker::observe_result`.

Take a harness retaining `harness = true` that implements JSON discovery
but does not honor `--include-ignored`. Have it list one test, then emit a
suite of one, start the listed name, report it ignored, summarize zero passed,
zero failed and one ignored, and exit 0. All records are valid. In
`test_runner/outcome.rs`, `lane_verdict` accepts the complete stream,
`terminal_names` includes ignored results and `terminal_count` is one.
In `test_cmd/verdict.rs::run_one`, `discovery_mismatch` compares only the
names and the zero-match branch is bypassed. The footer says PASS even
though no test body ran. A mixture of executed and ignored matches hides
the skipped subset too. The exact one-test form has the same problem.

Make focused reconciliation check each selected name's disposition against
the requested ignore mode. Keep ordinary check lanes that deliberately skip
ignored tests separate. Test both an all-ignored and a mixed response.

## TST-004 - A late result can erase a deadline before the watchdog observes it

Reported from: test-runner.

`docs/commands/check.hygiene.md` says exceeding the cap fails and stops the
run. In `test_runner/deadline.rs`, expiry is a predicate on the current
tracker contents. `observe_result` removes a start, records the elapsed
duration and resets progress without checking whether a deadline passed.
`observe_start` and `observe_suite_start` can likewise overwrite an expired
progress clock. Nothing checks the recorded durations for overruns.

For a shared harness, let A run 20.1 seconds while the watchdog is delayed
at its wakeup. Let the stdout reader take the tracker lock first, record
A's terminal result and start B. The watchdog now sees only B and fresh
progress. A can appear as 20.1 seconds in timings beside a green verdict.
This requires neither forged output nor a lost record. A delayed watchdog
can also lose a one-test wall expiry. `run.rs::wait_child` returns a ready
exit without consulting the wall and the caller rings `done`. The watchdog
returns on that bell even if its deadline has passed. There is no later
wall check. The shim similarly skips already exited peers.

Separate recording an exceeded budget from delivering signals. Latch the
first expired clock before mutating tracker state, and arbitrate observed
exit and wall expiry in one place before retiring the watchdog. Test with
controlled timestamps and a delayed watchdog, including a child already
gone at enforcement. A late verdict need not send a signal to a dead child.

## TST-005 - The shim can charge completed work as idle time

Reported from: test-runner.

The idle ceiling in `docs/commands/check.hygiene.md` covers a quiet window,
including gaps between harnesses. `Session::watchdog` in
`test_runner/harness_shim.rs` refreshes its session-local `idle_since`
only on a poll that sees an executing, still-live tracker. It skips exited
peers before looking at their progress. The drain never publishes a session
progress timestamp.

Suppose Cargo builds for 298 seconds. A short harness starts, runs tests
and exits between two 250 ms polls. Cargo then spends three seconds starting
another harness or preparing rustdoc. With no shared-stream test events,
the session kills the group at 300 seconds even though it has just observed
test results and the gap is about two seconds. Multiple short harnesses can
all disappear from this clock.

Publish validated progress to a session clock independently of the polling
schedule. Retire a peer's active deadline on exit while preserving the most
recent activity for the next gap. A deterministic test can put a completed
tracker between two idle samples just before expiry.

## TST-006 - Serial admission keeps every exited harness's pidfd until Cargo exits

Reported from: test-runner.

The shim is intended to supervise successive harnesses one at a time with
bounded concurrent admissions. In `harness_shim.rs::hand_off_pipe`, every
accepted peer adds an `Arc<Harness>` owning an `OwnedFd` to
`Admissions::harnesses`. Nothing removes it during the session. The
watchdog clones the entire vector and polls even already retired pidfds
on every pass. The session also keeps every drain join handle until
`finish`, and `totals` needs the trackers afterward.

With a low soft descriptor limit and many integration targets, a succession
of tiny, correctly exiting binaries consumes the descriptor allowance even
with only one live peer. A later accept, pidfd open or pipe creation fails.
Strict admission then fails the sweep. The permissive path can lose isolation
or its listener. The cost of polling also grows with past work.

Keep a live peer set and retire pidfds once exit is known. Drain ownership
has a different lifetime because descendants can hold a pipe open. Fold
finished drains into accumulated timings and evidence. Verify bounded open
descriptors across more sequential harnesses than the soft limit.

## TST-007 - Thread creation failure abandons an already spawned group

Reported from: test-runner.

`reference/check-internals.md` assigns the runner ownership of the reap.
In `test_runner/run.rs`, after spawning and registering a child, the runner
uses infallible `thread::spawn` for presentation, readers and the watchdog.
`procgroup::drain_to_buffer` does the same for listings. The shim watchdog
also uses this form. Failure to create a thread panics, for example when the
child consumes the remaining tasks in a constrained cgroup.

The explicit `abandon` path covers missing pipes and a failed acceptor
start, but unwinding through any of those other starts drops the child
without waiting. `shutdown::GroupReaper::drop` unregisters the group and
`LeaderHandle::drop` decrements the counter. Neither reaps it. A caught
worker panic can thus leave a zombie or a running group without a supervisor.
Parent-death signaling of the leader supplies no wait and does not cover
its descendants.

Give the spawned child a cleanup owner until a completed wait disarms it.
Use fallible worker starts and cancel any workers already started on setup
failure. Inject failure at each spawn after child creation, including the
second listing drain, and verify the wait and registration lifetime.

## TST-008 - Repeated sweep names overwrite preparation failures

Reported from: test-runner.

`profile.rs::resolve` calls `unique_labels` only when composing `lanes`.
An ordinary profile with `sweeps = ["all", "all"]` passes
`config_parts/check.rs::validate_check_against_test`, which checks that
each reference exists. `resolve_single` returns two declarations labelled
`all`. This also applies to an inherited list.

The check test phase uses `Dedupe::Never` in `check_cmd/selection.rs`.
`check_cmd/prepare.rs::build_profile` runs both warm-ups, then inserts
their outcomes into `ProfileBuilds::lanes` by label. The later insert
overwrites the earlier result and held diagnostics. Preparation removes
the single entry on the first lookup. A transient failure followed by
success can disappear, and a later failure can be charged to the first
occurrence. This breaks the warm-up contract that a failed lane is reported
without retrying it. It also explains why the resolver already reserves
unique labels for composed profiles.

Use the lane index for handing off results and apply collision numbering
to every resolved list at its final display boundary. Preserve both
occurrences in existing configs. Check the two opposite warm-up outcomes
in both orders.

## TST-009 - Support builds ignore the requested compile concurrency

Reported from: test-runner.

`docs/commands/test.md` and `cli::schema::TestCmd` describe `-j COUNT` as
Cargo's parallel compile jobs. For a sweep with `build_packages`, try
`-j 1` with a cold support binary. `test_cmd/plan.rs::cargo_head` adds the
limit to the harness build and doc invocation. Neither `run_pre_build` nor
`pre_build_argv` receives the value. Both initial preparation and
`test_cmd/run.rs::recheck_sweep` therefore run the support compile at
Cargo's ambient job count. A large part of the build can exceed the
operator's requested concurrency.

Render the compile job setting through a common Cargo argument builder for
both build types. Check the logged argv for preparation, recheck and a
drift-triggered re-preparation.

## TST-010 - A timeout drops earlier failures in the same harness

Reported from: test-runner.

`docs/commands/test.md` promises every reported failure in the footer and
the full failure set for each repeat. Run a shared harness with two matches
in order. A fails an assertion and B hangs. The reducer already holds A's
failed terminal event when the watchdog records the kill.

In `test_cmd/verdict.rs::run_one`, the `BudgetBlown` branch returns before
the call to `failed_tests`. `report_hung` returns a `RunReport::timed_out`
with just one generic harness failure. `RunReport::merge` can preserve
earlier harnesses but cannot recover A. The journal can still have A's
event and the live console may have shown panic text. The footer and
`-N` failure group omit A, and the group even loses B's available name.

Reduce named failures before adding the terminal cause. Preserve the
stop decision separately from the roster, including exact versus suspect
attribution. Check the footer and summary with a failure followed by a
hang and a third matching test that must never start.

## TST-011 - Timings lose completed tests on stop and invent unfinished tests on teardown

Reported from: test-runner.

`docs/commands/test.md` promises timings even on stopped runs, measured
from start to result, and a special row for a test killed before finishing.
Three paths contradict that description.

- In `test_runner/run.rs::run_libtest_with_stdout_cancel`, a stop returns
  `DevError::Interrupted` after recording exit but before extracting the
  completed tracker rows. `test_cmd/verdict.rs::run_one` propagates the
  error before `record_timings`. Interrupt during B after A passed in the
  same harness and the closing output can say `timings: no tests ran`.
- `record_timings` appends a did-not-finish row for every `HungTest`.
  Under `--timeout`, let A pass, summarize and then hang in process teardown.
  A is already in `completed`. The wall expiry names A by selection and
  appends a second row saying it never finished. A constructor hang likewise
  creates a test timing before any start, and an idle Cargo timeout can add
  an unattributed test. These are real invocation failures but do not
  measure unfinished test bodies.
- `test_cmd/run.rs::run` decides whether to show labels by comparing the
  collected rows with each other. Under `-N 3`, a cap in iteration one
  leaves a single label and `check_cmd::emit_timings` drops it. The same
  happens if only one of several sweeps has matches.

Export completed rows independently of the final result. Snapshot the
in-flight starts at the verdict and distinguish invocation duration from
test duration. Select the label policy from the plan and requested repeats.

## TST-012 - Identical protocol failures form distinct flake groups

Reported from: test-runner.

`docs/commands/test.md` promises that the same failure set within one sweep
prints in full once and groups under one count. Give the same harness the
same duplicate start on every iteration of `-N 3`. `events.rs::StreamTap`
allocates a fresh process-wide stream number each time.
`outcome.rs::record_reasons` embeds that number in the diagnostic through
`StreamOutcome::label`. `test_cmd/verdict.rs` copies the rendered diagnostic
into `Failure.what`, which `Failure::key` uses verbatim. The three identical
violations therefore produce three first sightings and three 1x groups.

Use a structured key containing the harness and protocol issue fields.
Keep ephemeral stream IDs in the detail shown for an occurrence. This also
avoids using unescaped pipe and newline delimiters as identity boundaries.

## TST-013 - The no-match message describes the superseded search

Reported from: test-runner.

The closing error documented in `docs/commands/test.md` says how many
harnesses were searched. `test_cmd/run.rs::run_ready` uses a fresh local
`ReadySweep` after drift. `run_sweeps` later computes `Searched::of(&ready)`
from the original vector. If a build input changes during discovery and
the replacement sweep discovers two harnesses instead of one, with no
match, the closing message still reports one. The re-preparation narration
and closing error can disagree in the same run.

Accumulate the effective search counts when each sweep settles, once per
sweep regardless of repeats. Cover a changed harness count on a superseded
plan with no matches.

## TST-014 - Doc-only rerun suggestions escape the output filter

Reported from: test-runner.

`docs/commands/test.md` says Cargo's rerun suggestion is stripped from a
doc-only run. `test_runner/cargo_stderr.rs::CargoLine` distinguishes
`error: doctest failed, to rerun pass ...` as `DoctestFailed` from
`TestFailed`. After the `Doc-tests` banner,
`test_cmd/display.rs::make_stderr_forwarder` suppresses only `TestFailed`
and forwards the doctest variant. `suppressed_stderr_diagnostics` makes
the same distinction when recovering diagnostics without a banner.
Handle both wrapper variants in the Cargo display policy while preserving
the diagnostic body and direct test output.

## TST-015 - Orphan retirement can skip the last ancestry check

Reported from: test-runner.

`docs/commands/check.hygiene.md` and the header of `src/test_orphans.rs`
say a relevant parent-chain gap keeps claimed registrations for the next
hold. In `reap_in`, the loop breaks on an empty selection or an exhausted
pass count before `order_targets` calls `require_ancestry`. This includes
the final census used to delete registrations.

For a deterministic fixture, claim two dead tokens. On the last census
give one a visible, nonexempt carrier whose parent is absent, and give the
other no visible carrier. Even though that census would fail
`require_ancestry`, the latter file is removed and no scan error is reported.
The empty-selection case also bypasses the reaper's own ancestry check.
This is separate from the documented choice to retire tokens whose
environments are unreadable. A visible carrier still protects its own file.

Validate the census before either using it for signal ordering or committing
retirement. Exercise the final pass with a gap and an unrelated registration
to distinguish retaining the whole claim from retaining visible tokens only.

## TST-016 - A forked child shares its parent's scratch allocator state

Reported from: test-runner.

The scratch allocator's PID check is confined to `cleanup`. A fork without
exec inherits `BASES`, the initialized run and a private copy of the taken
names. In a single-threaded fork after initialization, parent and child can
both receive the same vacant `Owner::path` for a previously unused pair.
The child can obey the documented lifetime rule by finishing before the
parent. The per-process privacy described in `docs/commands/check.test-lanes.md`
thus holds across exec but has a fork-only exception. At minimum make the
ownership boundary explicit and reject use of an inherited run on PID
mismatch. Reinitializing arbitrary inherited locks after multithreaded
fork would require a different design.

## TST-017 - A listing read failure hides a simultaneous timeout

Reported from: test-runner.

The listing failure precedence in `reference/check-internals.md` covers
timeout before incomplete capture. `ListingRun::settled` does that for
cancellation, but `run_listing` returns a build error for a read error,
panic or unsettled worker before constructing `ListingRun`, losing a
simultaneous timeout. Preserve both facts and report the timeout first.

## TST-018 - The qualified-skip rule gives nextest profiles an impossible instruction

Reported from: test-runner.

The profile filter documentation in `docs/brokkr.toml.sweeps.md` says
qualified skips require process isolation. `LaneExec::applies_qualified_skips`
also accepts nextest, and `LaneExec::resolve` rejects adding process
isolation to nextest. The standalone filter rule gives an impossible
instruction for a nextest-only profile.

## TST-019 - The test help misdescribes doctest timing and the timeout refusal

Reported from: test-runner.

`src/cli/schema.rs::TestCmd` says doctests are not timed. The doc-only
branch of `run_iteration` supplies the same timing sink to `run_one` as
the direct branch. Valid rustdoc start/result events reach that sink.
The help also omits the pre-build refusal of `--timeout` when any eligible
sweep is doc-only, as does the timeout section of the command manual.
