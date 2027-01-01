# Keeping the build solver and the store right

Written 2026-12-31, at 55827c7d. Checkout identity is done in 7cf5481a.
Landing 1 is done in 40ea9d8c and landing 2 in 65a7d255.
Landing 4 is done in 24428380 and documentation variants in 39f94f82.
The rest of landing 3 and landings 5 and 6 remain.

`brokkr-cargo` works out which directories a build uses, and the build store keeps those that
something needs (`reference/cargo-front.md`, `reference/build-store.md`). A change almost anywhere
in brokkr can break this while every check stays green: builds are wrong, repeated for nothing,
deleted too early or never deleted.

Two agents were asked separately how that can happen and how to build brokkr so that it can't. Two
others reviewed the merged plan. For each problem the aim is the highest step that can be reached:

1. The code makes the mistake impossible.
2. A check or test fails when somebody makes it.
3. Agents working in brokkr are told, where they see it before they make it.

Almost everything here comes from reading the code. What was seen or measured says so.

## The core of it

One build is described by hand in several places, and nothing compares them on real builds:

- the cargo arguments of the phase
- the list of what to keep (`src/front/configured.rs`)
- the list of what the budget must spare
- the name of the build's owner
- the variables that make it another build (`build_variable` in `src/front/mod.rs`)
- `check --graph`, which lists every build once more (`src/check_cmd/graph_cmd.rs`)

Four questions are answered from this, and each needs its own evidence:

1. What does a green check promise to have examined or run?
2. What did cargo resolve, what was asked for, and what ran?
3. Which files are safe to use now?
4. Who wants files kept, who is using them, and what can go?

A perfect keep list can keep a stale program forever. Comparing a warm check with a cold one misses
a test that both left out.

## Rules any design must meet

- What the checks in our projects catch today, they still catch.
- Many agents in many projects share one machine, one target directory, one lock and one budget.
- Existing brokkr.toml files load and mean the same.
- brokkr's own brokkr.toml uses a new key only once every host's brokkr knows it.
- An install doesn't break commands that already wait in the queue.
- The comparison with the toolchain's cargo in `cargo-front/tests/` stays. It is the only guard
  against reading cargo wrongly.

## What is wrong today

### Wrong results

Non-nightly compilers still rely on timestamps. Cargo can't check inputs a script or macro
doesn't report. See "Freshness" in `reference/cargo-front.md` for the limits. A plan can still
omit an edge if every unit remains reachable and no reference dangles.

### Work repeated for nothing

| Problem | When |
|---|---|
| Inputs that change cargo's fingerprint but not the directory | Another cargo home, linker, nightly date or path remapping. Two builds then overwrite each other each time. The swarm's 739 rebuilt units were this |
| Plain cargo after `run`, `install` and the launch probe | It can compile again: after an edit in between, with another toolchain, or for `install` with a `.cargo/config.toml` in the member. The program installed can differ from the one built first |

### Deleted too early, or never

| Problem | When |
|---|---|
| Plain cargo's own output | Installing `brokkr-cargo` and brokkr's self-install build in the shared `release/`, which nothing cleans. 510 MB on plantasjen |

Don't narrow the doctest part of the keep list to sweeps with `doctests = true`. A complete claim and
a forwarded `--doc` build doctests for others too.

### Not tested

| Problem | Why it matters |
|---|---|
| Three lists of which cargo commands compile: `is_build`, `cargo_build` in `src/disk_gate.rs`, `NO_BUILD` in `src/cargo_env.rs` | An unknown one goes to plain cargo, and `output::run_cargo` asks none of them |

Killed builds hidden by PID namespaces are covered by fc89498e, ef9a4ffe and 7401cf47.
A hidden build script can still write after the front end dies.

## What to build

### 1. Repair the real faults

Done in landing 1, including checkout identity from 7cf5481a.

### 2. Old modification times

Done for nightly and the script and documentation inputs below. See landing 1 for the measurement.

### 3. Test what is in the tree

Done in landing 2. Keep the comparison with the toolchain's cargo in the root check.

### 4. See what happens

This comes before the rewrite, since it shows whether the rewrite made something worse.

- Documentation and build scripts count as work, in the report and in history.
- Every compile says why: new, source changed, dependency changed, or which other input. Cargo works this
  out already. Unknown is reported as unknown.
- The store keeps a short record of what it deleted, when, by which command and why. A build that is
  wanted again after that is reported as such, and not as new.
- A rebuild that no changed file or dependency explains is a failure in brokkr's own check.

### 5. One test of the whole

The tree's own brokkr, front end and store on a small workspace, through steps from a seed: edit, narrow
with `-p`, test by name, change features, kill, change config or environment, switch checkout, clean, fill
the disk. After each step:

1. The same command again compiles and documents nothing.
2. A, then B, then A compiles nothing the second time, and so does full, narrow, full.
3. Results are those of an empty target: diagnostics, the tests that ran, exit status.
4. After a full check the disk has what building each configured build in an empty target gives, plus the
   documented extras: one-off builds, and cargo's `tmp/`. All files count, not only unit directories.
5. No configured build is gone.

- Expected answers come from outside the code under test: hand-written cases, cold builds, and a compiler
  wrapper that counts.
- A list of what each check must run guards against a test that disappears from both sides.
- Put known faults in on purpose, to prove that the test sees them.
- Exceptions: fixture lints, which rebuild on purpose, doctests, evictions and recovery.
- A few fixed seeds run in `brokkr check`. Long random runs go elsewhere, and what they find becomes a
  fixed case.

### 6. Documentation

Done independently of step 4. Cargo still decides freshness and
replays the warnings under each sweep. See "Documentation checks" in
`reference/cargo-front.md`.

### 7. One list of builds

The rewrite. One function turns the config into declared builds, each with its checkout, sweep, packages,
operation, targets, environment and owner.

- The store takes only a build from that list, a narrowing of one, or an explicit one-off with a reason. No
  phase can make up an owner. Requests have typed fields, and brokkr doesn't parse its own cargo arguments.
- What to keep, what to spare and `check --graph` follow from the list. What to spare covers the whole command
  and every store, before the first eviction.
- The front end reports the facts: which roots exist, whether dev-dependencies took part, the layout. Planning
  all roots must not replace, refresh or protect those that weren't selected. Desired, requested and actually
  built are kept apart.
- Other targets can resolve other features, so each real resolution has a graph of its own.
- The store gets simpler too: `selections`, its copy of cargo's dev-dependency rule and the targets in the
  census go. Otherwise the rules only move.
- Forced rebuilds of fixtures go through the store, not around it.

It removes `configured.rs`, the spare list, the graph's own list and owner names as strings.

### 8. Plain cargo never compiles

- One closed set of cargo operations: compile, query, launch, install, bootstrap. It is enforced where every
  child is started, and an unknown one is an error.
- `run` and the launch probe start the program from what the front end reports.
- `install` is planned once, from the member, and that result is published with cargo's own rules for
  ownership, conflicts and stamping. Calling cargo's install from the front end isn't enough, since it resolves
  and compiles again.
- Bootstrapping `brokkr-cargo` and brokkr's self-install stay as exceptions. They build in a directory of their
  own that is removed afterwards.
- brokkr finds the front end by a compatibility name, so that the old and the new one are installed side by side
  and queued commands keep theirs. The name is derived from the plan format, the planner, the layout and the
  pinned cargo. `FORMAT` stays as the version of the file.

## Where the reviewers disagreed

| Question | Opus | codex | Taken here |
|---|---|---|---|
| What comes first | The real faults | Isolated tests, then evidence | The real faults: one is live |
| Old modification times | Late, rare in practice | First, highest severity | Early: rare, but it gives a wrong result |
| Eviction while a build starts | Safe | A gap | A gap, checked in the code. The lock makes it unlikely |
| `install` through cargo's own function | A start | Only moves the fault | Plan it once |
| Name of the front end | From the plan crate | From everything that matters | The wider one. Side by side it costs nothing |

Neither wants the separate build service from the first round. One writer is what the global lock gives
already, and storing cargo's incremental state unchangeably would be a second cache with its own cleaning.

## Decided by the reviews

- **Build variables from the shell** still work, as a one-off. They never replace configured builds.
- **No size limit by default.** The right number differs by host, and a wrong one makes projects evict each
  other. brokkr reports what no configured build needs, and warns when it grows.

## What to tell agents

The guidance on changes that affect builds is in `AGENTS.md`. Keep it current as the remaining
landings automate the checks.

What no check can decide, and has to be told:

- whether a new difference between two sweeps is worth its disk space
- that moving the pinned cargo takes somebody who reads what changed in its hashing and layout

## Landings

Six jobs, one after the other, each for one agent. The sections above are the specification, and a landing
says which part is yours, what isn't obvious from the code, and when you are done. If something here turns
out not to work, do what works and correct this file.

| | Landing | Steps | Size |
|---|---|---|---|
| 1 | Done in 40ea9d8c, including old modification times | 1, 2 | Medium to large, many small parts |
| 2 | Done in 65a7d255, one workspace and side-by-side front ends | 3, the name from 8 | Large, and the least certain |
| 4 | Done in 24428380, one test of the whole | 5 | Medium to large |
| 3 | Documentation variants done in 39f94f82. Reasons remain | 4, 6 | Large |
| 5 | Plain cargo never compiles | 8 | Large |
| 6 | One list of builds | 7 | The largest |

For all of them:

- Start from a master that has the checkout identity fix. It changes the same files as landing 1.
- Read `reference/build-store.md`, `reference/cargo-front.md` and "Builds through the front end" in
  `reference/check-internals.md` first. Correct them, and `docs/`, in the commit that makes them wrong.
- `brokkr check` in the root must be green, and until landing 2 also `brokkr -C cargo-front check`. Several
  commits are fine if each is green and works by itself.
- Every fault gets a test that fails without the fix.
- What other projects' checks catch today, they still catch, and their brokkr.toml files mean the same.
- **`FORMAT` must not change before landing 2 is installed.** An installer that only knows the plain name
  still needs that program to read its requests. Verify the matching link on every host first.
- **A new version of the store's records does the same to waiting commands:** an older brokkr refuses
  records that are newer than it. Do without a new version where a column can stay unused or a table can be added. If one is
  needed, say so in the commit message, so that brokkr is installed while the queue is empty.
- When you are done, remove from "What is wrong today" what is no longer wrong, mark the landing as done
  with its commit, and take out of the `AGENTS.md` text what brokkr now enforces.

### Landing 1: repair the real faults

The store replaces selected roots only. A forwarded build option or a build variable inherited
outside the config makes the affected sweep ad hoc, with the same owner for budget protection.
A host can declare inherited names in the user-only `build_env` array. Lanes still have separate
parts. Reconciliation uses the invocation workspace, its full metadata and its own config.
The member list follows the phase, including implicit install selections and skipped members.
There is no comparison without a project config.

The store checks plans before settlement and treats a bad recovered plan as absent. Eviction
checks the live attempts again under its write transaction. Budget enforcement queues every
store it opened. A records reset moves the owned Cargo tree aside after recovery. Schema 5
keeps the unused environment and definition columns. The plan format stays at 2.

The original-time test reproduced a false pass by replacing 7 with 8 in a test and restoring
the source time. The fix requests both checksum settings on nightly and passes them as arguments
to the second cargo. Putting the switch only in the front end broke launch probes with an
installed front end during development. Putting it in the request lets queued commands and
both halves of installation use their own settings. Documentation and script runs have local
content digests. Dropping only a script's fingerprint reran the script but left a dependent
program stale. Removing its saved stdout too made Cargo propagate the change.

On bygg, a front-end check of brokkr's 488-unit workspace graph in a private target took
10.04s cold with timestamps. Switching that same target to content took 10.12s. Both ran
435 compilers. Five unchanged checks on each side ran none. Median wall time went from
448 ms to 454 ms. This trial isolates Cargo's switch. It includes front-end startup and
planning, not the rest of brokkr's phases. Expect a one-time recompile of each distinct
unit as projects use it, including registry dependencies. Projects that share a unit reuse
its conversion. A command that switches the method back can repeat that cost.

A separate end-to-end `brokkr check -p brokkr` in a private target rebuilt 787 artifacts
cold and 2 on the next timestamp run. Switching to the local debug CLI and front end
rebuilt 787 with none fresh. The next run reported 791 fresh, zero rebuilt. The switch
took 74s and the warm run 25.1s. The installed CLI took 59s cold and 22.4s on its second
run. Those times include different CLI builds and their prose checks. Use the controlled
trial above to estimate checksum overhead. Repeating the warm check with the final pair
reported 791 fresh, zero rebuilt in 25.2s.

### Landing 2: test the tree's own front end

Done in 65a7d255. The two programs share a workspace and lockfile with rusqlite 0.42.
The root Cargo config sets the release channel. The root check builds the front end as
a support package. Keep the member's brokkr.toml for the focused check. Without it,
the member runs the root textlint rules with the wrong source paths.

A warm check on bygg with 7401cf47 reported 1,492 fresh artifacts and zero rebuilt in
16.1s. A deliberate compile error in cargo-front/src/main.rs failed the root check.
Tests refuse build paths outside scratch. The graph comparison captures arguments
before planning and checks the keep list both ways. It covers the default, workspace,
group, alone, support, lint, member, documentation and test selections. Fixture lints
and complete-claim inventory builds are outside that graph. Forwarded doctests add
specific entries to the keep list.

The plan format stays at 2. The newly installed front end publishes a hard link to
itself in a post-install step, so even the first upgrade creates the matching name.
The installer can then replace the plain name while building with its own ID.
The rustc guard checks capabilities and leases without checking the parent's name.
The stray scan recognizes both names. See `reference/cargo-front.md` for retirement.

Private installations on bygg worked from 7401cf47 and 059f6f78, with the plain
front end replaced by a format-1 build from before 8cbd9d5e, and with only the
new CLI installed. The private release profile used opt-level 0. An older CLI
needs its own readable store for a direct upgrade. The store schema is now 6.
Deploy landings 1 and 2 together with an empty queue. Verify the compatibility
name with `brokkr version` on every host before changing the format.

### Landing 3: say why something was built

Step 4 remains. Adding fields to the outcome will need another format.

- **Reasons.** Cargo has them as data, without reading its text: `LogMessage::UnitFingerprint` has the unit's
  index, which is the plan's, whether it was new, stale or fresh, and the cause. It comes for documentation
  and build scripts too. `create_bcx` in `cargo-front/src/build.rs` gets no logger today. **A logger
  made from a copy of the build config with `timing_report` set doesn't work:** cargo writes its HTML report whenever
  the logger has messages, and on a check it then fails, since that directory was never locked. It takes a small
  change to the cargo we link, or there are no reasons. See part 3 of `build-profiling.md`, and decide before
  starting. The type of the cause is private to cargo, but it serializes. It can hold environment values.
- The outcome has one entry for each unit that was worked on, with its kind and reason. Map cargo's causes to
  new, source changed, dependency changed, another input with its name, and unknown. Never print the value of an
  environment variable.
- History and the report take the counts from there. `runtime_budget::cargo` leaves out artifacts without files,
  which is why documentation shows as 0 rebuilt. Old history rows must still read.
- **Deletions.** The store records what collection and eviction removed: directory, time, command and reason
  (config changed, replaced, expired, evicted, checkout gone). It is limited in number. A unit that is new to cargo
  and in this record is reported as deleted earlier, with the reason.
- **brokkr's own check fails** on a rebuild with another reason than new, source changed or dependency changed.
  Other projects only see it reported. Exceptions: fixture lints, a unit that a killed or failed build left,
  and what the deletion record explains. Every one of those has a reason of its own.

Done when history shows documentation and the reasons and deletion records above work.

### Landing 3 documentation variants

On bygg an unchanged straumr check called rustdoc 111 times for 27 targets.
Every call changed that target's previous fingerprint. In 48 cases only
the dependencies differed. Cargo checks that the index exists and uses
the unit's separate timestamp for comparisons. There is no need to copy
or retime the page for each variant.

Format 5 names the private directory in the plan and distinguishes a
diagnostic request from a site. The store schema stays the same. The
unit's hash goes into place last with its JSON, timestamp, dependency
information and messages. The input digest stays in the private directory.
No changes to Cargo, the outcome fields or history.

Compared the installed release at 40df8152 with a local release of the
change in 39f94f82, on bygg. Each private clone used the same private
target before and after. The table gives three unchanged full checks
after a priming check on each side. Times come from check history, which
excludes lock waits. A RUSTDOC wrapper counted documentation calls
separately from capability probes and doctests. The inherited wrapper
made the measured builds ad hoc. The sequence test declares the wrapper in
`build_env` and checks configured retention.

| Project and phase | Before | After |
|---|---|---|
| straumr a2f92379 full | 92.14s, 89.85s, 89.98s | 84.29s, 81.90s, 81.15s |
| straumr rustdoc | 13.9s, 14.2s, 13.9s | 5.1s, 5.0s, 5.1s |
| straumr documentation calls | 111, 111, 111 | 0, 0, 0 |
| bifrost eb43b88c full | 29.25s, 28.83s, 28.50s | 28.25s, 28.55s, 28.05s |

All 29 documentation sweeps still ran, as did all 22 doctest calls.
The full check passed 9,517 tests with 42 ignored. The 122 documentation
units in the plans used 111 private directories. They occupied 2,727,936
bytes on disk after priming and after the last check. History reported
zero rebuilt artifacts on both sides.

Bifrost has no rustdoc phase. Its default `edit` profile covers all 13
sweeps. Each run passed 36,879 tests and ran three doctest calls.

### Landing 4: one test of the whole

Done before landing 3. See "Checking build sequences" in `reference/build-store.md`.
The wrappers count work without the outcome. There are no reasons yet.
The two-variant documentation case requires a warm repeat and checks a
different broken link under each sweep. The single variant also replays
its warning without a compiler or rustdoc call.

The original shell case narrowed by package. It missed the loss of sibling
test targets. Under inherited `RUSTFLAGS` the test now runs a full check,
`check -- --test run`, then a full check again. Both later runs must be
warm. Separate cases alternate a shell with the configured build and two
values of the same flag. The plain cold check requires 14 compiler calls
and the two-sweep check 26. A Clippy warning in an integration test must
appear on the first check and again without compiling.

A release sweep widened by link-time optimization stays warm across an
unrelated dev check. Without a name filter it must still run only the
selected package's tests. Two checkouts sharing a target both exist before
either builds. Edits with restored modification times cover a script input,
Rust source and a documentation link. A test between two documentation
runs or two doctest runs must leave the second warm.

The budget cases set `build_budget` to one byte in the private home,
including a run that must evict builds in another store. Collection runs
while the front end waits for a compiler, before the wrapper kills that
front end. The interruption case leaves brokkr itself alive.

On bygg the 20 sequence cases took 45.9s serially. In a parallel check
the inventory case took 3.9s and the longest sequence took 8.7s. The
test phase took 13.3s. The wrappers and test records decide the verdict.

Deliberate faults tried locally, then removed:

| Fault | What failed |
|---|---|
| Retire sibling test targets under a shell flag | One compiler on return to the full check |
| Skip Clippy and report success | Missing failure for the warning and only 14 of 26 compiler calls in two sweeps |
| Omit test builds from the census | Six compilers on the return to release |
| Keep all tests for an explicit test target | Extra bin test files after narrowing the config |
| Drop the app to shared edge from the plan seen by the probe | The direct dependency assertion |
| Ignore directories held by a live attempt | Collection removed files under the compiler |
| Let documentation variants overwrite each other | The two-variant warm check |
| Leave out the extra sweep | Missing records from the program and library |

The file comparison covers two feature sweeps of the library alone and
a change of target selection in the app. It checks paths under the store's
Cargo target with incremental compilation off. It doesn't compare bytes.
The two-package case checks records and compiler counts across a library
test between full checks.

Generated runs vary the checkout, features, shell flags, input edits,
clean and the selected test. They require a warm immediate repeat but
allow any compiler count on the first run in the reused target.
Interruption, eviction, documentation and release are separate fixed
cases. No concurrent edits, real disk exhaustion, fixture lints, launch
probe, run or install. No new brokkr fault found.

### Landing 5: plain cargo never compiles

Step 8, without the name, which landing 2 did. It comes before step 7 because it doesn't need the list, and because
the list is then written for the final set of operations.

- **One set of operations** replaces `is_build` in `src/front/request.rs`, `cargo_build` in `src/disk_gate.rs`
  and `NO_BUILD` in `src/cargo_env.rs`. Check it in `ChildPolicy` (`src/process/spawn.rs`), where every
  child starts. A project's own `[cargo_env]` commands, script checks and tests that start cargo stay as they are.
- **`run` and the launch probe** start the program from `Outcome::programs`, as `crit` does. Same as cargo:
  runner, working directory, arguments, library path, the variables cargo sets, signals and exit status. Compare with a
  real `cargo run` in a test. The probe learned its environment from cargo. `src/launch/` has what depends on it.
- **`install`** is one request, planned from the member's directory so that its own cargo config counts, and brokkr
  publishes that result. `cargo::ops` exports `InstallTracker` and `resolve_root`, so the front end can keep cargo's
  records without its install function, which resolves and compiles again. Keep: refusing a program that another
  package owns, `--locked`, which features and profile are used, replacing by rename, removing what the package no longer
  has, what a failure half way leaves, and brokkr's stamp. `cargo uninstall` and `cargo install --list` still work.
- **Two exceptions stay:** the first `brokkr-cargo`, and `install_self`. Each builds in a directory of its own
  below the project's `.brokkr`, which is removed afterwards, also after a kill. What they left in the shared `release/` before
  can't be told from other people's files. Say in the commit message that it can be deleted by hand.
- What only passed settings to the second cargo goes: `pins`, `pins_beside`, `pin_program_resolver` and what
  landing 1 added. The comparison with the toolchain's cargo in `cargo-front/tests/` stays.
- This landing must install itself: the brokkr of landing 4 installs this one, and this one installs itself again.

Done when the wrapper from landing 4 sees no compiler after the front end has ended, for `run`, `install` and the
probe, also with an edit in between and with a `.cargo/config.toml` in the member.

### Landing 6: one list of builds

Step 7. The largest, so do it in this order, with a green commit after each part:

1. **The list.** One function from config, members and profiles to declared builds. The planning of the phases is
   where the truth is today (`plan_check`, `src/check_cmd/selection.rs`, `src/check_cmd/prepare.rs`), so the
   list comes from there and not from a new reading of the config. The keep list, the spare list and
   `check --graph` become views of it. `configured.rs`, `ACTIVE` and the graph's own walk go, and so does the
   comparison from landing 2, which has nothing left to compare.
2. **Typed requests.** Every caller of `front::run` and `front::plan` hands over a declared build, a narrowing of one,
   or a one-off with a reason. `Store::begin` accepts nothing else, and only the list can make the first two. Then
   `src/front/request.rs` reads only what a user forwards after `--`. A failure report still shows a
   cargo command.
3. **The store.** The front end reports all roots of the domain beside the selected ones, and whether
   dev-dependencies took part. `FORMAT` goes up. `selections`, `dev_dependencies` in `closures.rs` and the targets in the
   census go. A root that wasn't selected is neither replaced, refreshed nor protected. One target filter can
   resolve other features than another, so roots are only comparable within one resolution.
4. **Fixtures.** `forget_package` in `src/check_cmd/fixture_lint/mod.rs` removes directories itself. Make it an
   operation of the store that is refused while another attempt uses them. The fixture must still be compiled each time.

- Before you start, save `check --graph` for the projects on the host. Afterwards it must be the same, apart from
  differences you can explain.
- A check that a member, a complete claim, a derived doctest or a fixture lint needs is in the list, or is a one-off with a
  reason. Nothing is built that isn't one of them.
- Don't run every `[cargo_env]` command only to make the list. It has the config's own variables, and the prepared
  environment joins when a build starts.
- Desired, requested and really built are three things in the records.

Done when a phase that wants a new build for a sweep doesn't compile until the list has it, and the test of the whole
is green without new exceptions.

### Where this differs from the steps above

- The name of the front end moves from step 8 to landing 2. Without it the first change of `FORMAT` breaks
  `brokkr install` and the queue.
- Plain cargo (step 8) comes before the list (step 7).
- Until landing 5 the switch for old modification times must also reach plain cargo.
- One workspace has a cost that step 3 doesn't mention: the brokkr that is already installed has to be able to install the
  merged tree.
