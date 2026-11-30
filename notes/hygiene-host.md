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

## HOST-006 - Startup still mutates the process environment

Sites: `src/main_parts/bootstrap.rs`, `src/startup.rs`, `src/check_cmd/nextest_lane.rs`.
Inherited run-env scrubbing and audit probe overrides still mutate the
environment before workers start. Single-key reads and implicit child
inheritance still use the process environment. In particular, the embedded
nextest engine builds its own commands and its Cargo environment overlay
cannot remove an inherited key.
Enforcement: pass startup environment values to remaining readers and make
every launch path accept the effective environment, including removals,
before retiring the early process mutations.
Reported by: config-cli-startup, host-fs-output, lock.

## HOST-007 - Nextest libdirs and Cargo JSON paths lose non-UTF-8 bytes

Sites: `src/check_cmd/nextest_lane.rs`, `src/executable_artifact.rs`, `src/cargo/metadata.rs`.
The embedded nextest engine uses replacement text for the host and target libdirs because `nextest-runner` stores UTF-8 paths. Cargo JSON artifact and metadata paths carry only the text Cargo reports. The reasons sit at each conversion site.
Enforcement: native libdirs upstream in nextest and a lossless path field in Cargo's artifact and metadata formats.
Reported by: cargo-integration, launch-and-install, bench.

## HOST-008 - The default parallel budget sizes for L3 without pinning

Sites: `src/cpu_topology.rs`, `src/check_cmd/parallel.rs`.
The shared snapshot sizes an unset libtest budget from the first usable L3 domain in affinity. The lane and its children retain their existing affinity. The default's package/core ID fallback can still merge reused IDs when sibling masks are missing. Nextest and hashing use the snapshot's OS logical count, while auto-sized libtest budgets also apply the visible cgroup v2 quota.
Enforcement: a user decision before changing the default domain or pinning work there, retiring the package/core fallback, or changing the logical default for existing nextest sweeps.
Reported by: check-orchestration, test-runner, config-cli-startup, host-fs-output.

## HOST-010 - Byte availability omits inodes, write size and quota

Sites: `src/host/storage.rs`, `src/disk_gate.rs`.
The shared probe measures available bytes. The gate warns and admits work
when that observation is unknown. It cannot predict how much a build will
write or account for inode exhaustion and quotas that statvfs does not
reflect.
Enforcement: decide which additional capacity failures should refuse a
write and obtain per-operation evidence for them.
Reported by: host-fs-output.

## HOST-016 - Some writes still lack planned disk destinations

Sites: `src/disk_gate.rs`, `src/build.rs`, `src/worktree.rs`.
Captured Cargo build and launch-probe recipes check Cargo's target and build
directories after environment preparation. Other commands retain the early
target probe, including check and test lanes, clippy, crit and install.
External scripts, project state, and install publication have no planned
capacity check.
Enforcement: supply the remaining commands' effective write paths at
admission and retire the early probe. See also `hygiene-cargo.md`.
Reported by: cargo-integration, lock, config-cli-startup, host-fs-output, worktree-clean-git-deps, launch-and-install.

## HOST-018 - Stable atomic replacement depends on caller exclusion

Sites: `src/atomic_write.rs`.
Stable staging still relies on the caller's command hold to exclude writers to the same staging name. Descriptor-relative identity checks detect substituted entries before rename and cleanup, with a race against anyone else able to mutate the directory. Durable replacement also relies on the caller's guarantee that the parent remains durably reachable through any intermediate symlinks.
Enforcement: claim stable names inside the staging API and define an authority model for directories with independent mutators.
Reported by: host-fs-output, convention-gates, visual-projects.

## HOST-020 - Directory pins use the legacy tree encoding

Sites: `src/preflight/digest.rs`, `src/datasets/status.rs`.
Tree hashing converts relative names lossily, omits empty subdirectories, crosses mounts, and hashes internal links by their raw target text.
Enforcement: a versioned byte-path tree codec with explicit traversal and coverage semantics that still verifies existing pins.
Reported by: bench, host-fs-output, visual-projects, results-server-and-stores.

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

## HOST-023 - Final diagnostics can repeat an already-reported failure

Sites: `src/main_parts/bootstrap.rs`, `src/error.rs`, `src/test_cmd/verdict.rs`, `src/check_cmd/verdict.rs`.
Top-level dispatch can print a second diagnostic for a failure the command already reported. Selected checks suppress errors marked as already printed. Some producers use the same marker for a first diagnostic, such as focused tests with no name matches, so suppressing it globally would hide the reason.
Enforcement: audit the producers and distinguish first diagnostics from failures whose evidence reached the renderer before choosing the final process output. See the reported-failure evidence entry below.
Reported by: test-runner, launch-and-install, lock, results-server-and-stores, config-cli-startup, host-fs-output, visual-projects.

## HOST-025 - Console and run-log state depend on call order

Sites: `src/output/console.rs`.
Console producers still address a process-wide session and pass rendered text.
Enforcement: pass the session explicitly to output producers and carry structured events through fan-out.
Reported by: host-fs-output, config-cli-startup.

## HOST-027 - Reported failures and cached errors can lose their evidence

Sites: `src/error.rs`, `src/cargo/metadata.rs`, `src/cargo_env.rs`.
`DevError::Reported` and `CargoEnv` carry a label and rely on earlier output they cannot prove happened. Check's repeated background verdict and audit inventory still use the metadata module's exhaustive error-copy helper. The helper shares contextual I/O, wait and SQLite causes, but still rebuilds plain I/O, spawn and lock causes from kind and text. Low-level helpers returning plain I/O still rely on callers to add context.
Enforcement: keep the evidence in the reported verdict or require the rendering boundary to supply a receipt. Share cached failures without reconstructing their causes, and extend the scoped source rule as more APIs preserve typed context.
Reported by: host-fs-output, results-server-and-stores, process-and-reservations, cargo-integration, config-cli-startup.

## HOST-029 - Tunable policies are not uniformly typed

Sites: the platform tunables index in `reference/check-internals.md` and
the subsystem owners it lists.
Enforcement: finish typing policies per owner with purpose, unit, default
and override metadata. Generate the index from those policies and expose
their effective values. Inject clocks and sleepers where test seams are
still missing. Add a scoped source rule against new policy literals at
call sites.
Reported by: all thirteen scopes.
