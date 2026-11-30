# Hygiene: host, environment, filesystem and output

Findings from the hygiene hunt: values with more than one owner, and assumptions about the host. Sibling files: `hygiene-cargo.md`, `hygiene-process.md`, `hygiene-stores.md`. Defects are in `bugs.md`. Nothing here has been verified.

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

## HOST-006 - Startup still scrubs inherited invocation keys

Sites: `src/main_parts/bootstrap.rs`, `src/startup.rs`, `src/check_cmd/nextest_lane.rs`.
Startup clears inherited run-env keys before workers start. Some single-key
reads and child launches still inherit directly from the process. The
embedded nextest engine builds its own commands for listings and tests, and
its Cargo environment overlay cannot remove an inherited key.
Enforcement: move the remaining reads and launches to the startup snapshot.
Give nextest a launch environment that supports removals before retiring
the startup scrub.
Reported by: config-cli-startup, host-fs-output, lock.

## HOST-007 - Nextest libdirs and Cargo JSON paths lose non-UTF-8 bytes

Sites: `src/check_cmd/nextest_lane.rs`, `src/executable_artifact.rs`, `src/cargo/metadata.rs`.
The embedded nextest engine uses replacement text for the host and target libdirs because `nextest-runner` stores UTF-8 paths. Cargo JSON artifact and metadata paths carry only the text Cargo reports. The reasons sit at each conversion site.
Enforcement: native libdirs upstream in nextest and a lossless path field in Cargo's artifact and metadata formats.
Reported by: cargo-integration, launch-and-install, bench.

## HOST-010 - Write size and separately enforced quotas remain unknown

Sites: `src/host/storage.rs`, `src/disk_gate.rs`.
The gate has no estimate of bytes or inodes an operation will need. It
also has no reading for quotas outside the figures statvfs reports.
Enforcement: obtain per-operation size and quota evidence before enforcing
anything beyond the observed byte floor and known inode exhaustion.
Reported by: host-fs-output.

## HOST-016 - Some writes still lack planned disk destinations

Sites: `src/disk_gate.rs`, `src/build.rs`, `src/worktree.rs`.
Cargo can load workspace-member config for `install --path` while retaining
the original launch directory. Metadata alone cannot resolve that layout
when those directories differ. Install roots selected by Cargo config
remain opaque. External scripts and build scripts can choose their own
destinations, and routine project state still has advisory pressure checks.
Enforcement: obtain the effective install destinations from Cargo and
allow writers to supply known output locations for the remaining operations.
See also `hygiene-cargo.md`.
Reported by: cargo-integration, lock, config-cli-startup, host-fs-output, worktree-clean-git-deps, launch-and-install.

## HOST-018 - Atomic replacement depends on directory authority

Sites: `src/atomic_write.rs`.
Stable staging claims exclude competing stable writers that share a Linux
network namespace and observe the same inode identity. Independent directory
mutators can still change entries between descriptor-relative identity checks
and rename or cleanup. Durable replacement relies on the caller's guarantee
that the parent remains durably reachable through intermediate symlinks.
Enforcement: decide which callers need stronger directory authority or
durable reachability guarantees before restricting their supported layouts.
Reported by: host-fs-output, convention-gates, visual-projects.

## HOST-022 - Remaining output presentation owners

Other check phases and harness discovery still assemble command lines outside
the shared renderer. Direct test reproductions omit launch environment values,
which may contain credentials under arbitrary names. Run IDs outside the
invalidation preview can still have ambiguous short forms. The path source
rule covers a subset of diagnostic modules.
Enforcement: migrate the remaining command producers and diagnose required
environment overrides without disclosing values. Use collision-aware short
IDs where a displayed prefix also serves as a selector hint. Extend the
diagnostic path rule as more producers distinguish operator locations from
wire paths. Carry typed console events through fan-out as described below.
Reported by: check-orchestration, test-runner, convention-gates, launch-and-install, lock, config-cli-startup, host-fs-output, results-server-and-stores, worktree-clean-git-deps, visual-projects, bench.

## HOST-023 - Legacy labels still reach the final diagnostic

Sites: `src/error.rs` and the legacy `DevError::Reported` producers outside
`check`.
Enforcement: distinguish command summaries and first diagnostics from echoes
at the remaining producers. The entry point still prints legacy labels
until those producers provide a report or return an explicit exit status.
Reported by: test-runner, launch-and-install, lock, results-server-and-stores, config-cli-startup, host-fs-output, visual-projects.

## HOST-025 - Console producers use a process-wide session

Sites: `src/output/console.rs`.
The shared printers submit typed events to a process-wide session.
Enforcement: pass the session explicitly to output producers.
Reported by: host-fs-output, config-cli-startup.

## HOST-027 - Reported failures can lose their evidence

Sites: `src/error.rs` and `DevError::Reported` producers.
Legacy verdicts still depend on separate output for their evidence. Some
phase reports are assembled across several calls or come from child streams.
Low-level helpers returning plain I/O still rely on callers to add context.
Enforcement: retain evidence for the remaining reports or use a receipt from
the renderer. Extend the scoped source rule as more APIs preserve typed
context.
Reported by: host-fs-output, results-server-and-stores, process-and-reservations, cargo-integration, config-cli-startup.

## HOST-029 - Tunable policies are not uniformly typed

Sites: the hand-maintained tables in the platform tunables index in
`reference/check-internals.md` and the subsystem owners they list.
Enforcement: move the remaining policies into owner declarations with
purpose, unit, default and override metadata. Extend the generated index
and scoped literal rules as owners migrate. Surface resolved values for
policies with host or config overrides. Inject clocks and waits in the
remaining timing loops, including listing and build-verifier polling and
the watchdog's threaded report and cleanup waits.
Reported by: all thirteen scopes.
