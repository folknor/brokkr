# Keeping the build solver and the store right

Written 2026-12-31, at 55827c7d. A plan. Checkout identity (step 1) is done in 7cf5481a. Nothing
else is started. "Landings" at the end cuts the rest into jobs for one agent each.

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

| Problem | When |
|---|---|
| A file that changes but keeps its old modification time | Cargo runs the old test program, and it can pass. Copies, restores and clock skew do this. Plain cargo has the same fault |
| A plan with a missing edge or unit is accepted | `Settle::roots` skips what it doesn't know. A damaged plan can retire good builds and call an incomplete one complete |

Two checkouts of one project in one target directory did run each other's tests, five times in one
evening. That is fixed in 55827c7d.

### Work repeated for nothing

| Problem | When |
|---|---|
| Documentation variants overwrite each other | Every check with several differing doc builds. Measured in straumr: about 21 s of a 47 s check that rebuilt nothing else. History shows it as 0 rebuilt |
| Another `RUSTFLAGS` or the like with `check -p x` | `retire_configured` drops the whole sweep's builds, not only those of `x`, without a message |
| Forwarded `--config`, `--release`, `--profile` or `--features`, in lanes that accept them | The run counts as the configured build and replaces it. `ForwardedArgs::build_override` knows these arguments, but only the required-test check asks it |
| Inputs that change cargo's fingerprint but not the directory | Another cargo home, linker, nightly date or path remapping. Two builds then overwrite each other each time. The swarm's 739 rebuilt units were this |
| Plain cargo after `run`, `install` and the launch probe | It can compile again: after an edit in between, with another toolchain, or for `install` with a `.cargo/config.toml` in the member. The program installed can differ from the one built first |

### Deleted too early, or never

| Problem | When |
|---|---|
| Only the first checkout that opens a target is compared with the config | A fixture or another checkout first: the real project isn't, or another project's list is applied |
| No brokkr.toml counts as the default config | On a commit without one, all configured builds of the checkout are dropped |
| Eviction doesn't look again | It reads what is in use, and removes incremental state in a later transaction without checking. The global lock keeps ordinary commands apart, nested ones share it |
| The keep list is too wide | It has a check for every member, also with no member check configured. Such builds stay after a config change |
| Trash in another store stays | When collecting was enough and nothing had to be evicted. It goes at that store's next command |
| Lost records | Linked programs and documentation outside the unit directories stay |
| Plain cargo's own output | Installing `brokkr-cargo` and brokkr's self-install build in the shared `release/`, which nothing cleans. 510 MB on plantasjen |

Don't narrow the doctest part of the keep list to sweeps with `doctests = true`. A complete claim and
a forwarded `--doc` build doctests for others too.

### Not tested

| Problem | Why it matters |
|---|---|
| Root tests use the installed `brokkr-cargo`, beside the program or on `PATH` | A change to the front end is tested with the old one |
| `brokkr check` in the root doesn't check `cargo-front/` | A change in `crates/build-plan/` can break it unseen |
| Three lists of which cargo commands compile: `is_build`, `cargo_build` in `src/disk_gate.rs`, `NO_BUILD` in `src/cargo_env.rs` | An unknown one goes to plain cargo, and `output::run_cargo` asks none of them |

Known and tracked elsewhere: a sandboxed command that can't see a killed build's leftovers
(brokkr#330).

## What to build

### 1. Repair the real faults

They are small and depend on nothing below.

- **Checkout identity.** Done in 7cf5481a. The workspace root decides which cargo directory is used and
  who has reserved a package. The workspace root together with the config that governs the command decides
  whose configured builds these are.
- **Replace only what was planned.** A root's builds are replaced when that root is planned, and by
  nothing else. Drop the rule that another definition retires the whole sweep. The two builds of lanes
  with different variables must stay apart.
- **Forwarded arguments that change the build make the run a one-off.** So does a build variable that
  the shell sets and the config doesn't, and brokkr says so in one line. A host that always sets one
  declares it in the user's config.
- **Compare with the config per checkout,** and only with that checkout's own config and full metadata.
  No config, no comparison. Two paths to the same store are one store.
- **Eviction looks again** at what is in use, inside the transaction that removes it.
- **A plan is checked before anything is retired:** unique units, no missing edges, paths inside the
  store, and an answer to the request that was made.
- Trash of every store that was touched is queued. After lost records, everything in the owned
  directory goes, not only what the records would have named.

### 2. Old modification times

The only known way left to a green check for the wrong code. Write the test, then try cargo's
`-Zchecksum-freshness` for the project's own code, as part of the front end. Unknown: what it costs, and
whether it needs a build from nothing. It doesn't cover documentation, build scripts or files a macro
reads. For inputs that cargo knows and it doesn't cover, compare contents or build again. State what is
left.

### 3. Test what is in the tree

- Root tests get the tree's `brokkr-cargo` and never the installed one, and the test says which one ran.
- `brokkr check` in the root covers the front end on every change to Rust code, not only to its own files.
- **Try one workspace first.** The two are apart because cargo and brokkr link different SQLite bindings.
  If brokkr can use cargo's version, `build_packages = ["brokkr-cargo"]` and the existing keys do the
  rest. Otherwise the root check runs the second workspace too.
- Tests can't reach a real target, store list or budget. Shared fixtures get an empty workspace of their
  own.
- Compare the keep list with `check --graph` over a set of configs, both ways: sweep, part, operation
  and targets. It compiles nothing, and finds a forgotten build at once.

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

The front end keeps the fingerprint, the messages and the placeholder of each variant apart, by unit. It
needs step 4 to show the gain, and nothing else, so it can move earlier. No sweep may be skipped, and cached
warnings must still appear.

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

It removes `configured.rs`, the spare list, the graph's own list, owner names as strings and the definition
hash.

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

Most of it should be error messages from the steps above. Until they exist, this could go into `AGENTS.md`:

> ### Changes that affect builds
>
> You are changing builds if you touch cargo arguments, a variable a child process gets, a profile, a
> sweep, a phase, or anything that starts cargo. Every check can stay green while builds are repeated
> or deleted.
>
> - Start builds only through `src/front/`.
> - A new build for a sweep must also be in `src/front/configured.rs`, in `check --graph`, and among the
>   builds the budget spares.
> - Never pass a value that differs from run to run. An input that changes cargo's fingerprint but not the
>   directory makes builds overwrite each other.
> - After a change in `cargo-front/` or `crates/build-plan/`, raise `FORMAT` if the meaning of a plan
>   changed, and run `brokkr -C cargo-front check`. The root's tests use the installed front end.
> - Run your command, then another one, then yours again, with nothing changed.
>   `brokkr check-history --details` must show 0 rebuilt for the last. It doesn't count documentation.

What no check can decide, and has to be told:

- whether a new difference between two sweeps is worth its disk space
- that moving the pinned cargo takes somebody who reads what changed in its hashing and layout

## Landings

Six jobs, one after the other, each for one agent. The sections above are the specification, and a landing
says which part is yours, what isn't obvious from the code, and when you are done. If something here turns
out not to work, do what works and correct this file.

| | Landing | Steps | Size |
|---|---|---|---|
| 1 | Repair the real faults, old modification times included | 1, 2 | Medium to large, many small parts |
| 2 | Test the tree's own front end, and install front ends side by side | 3, the name from 8 | Large, and the least certain |
| 3 | Say why something was built, and keep documentation variants apart | 4, 6 | Large |
| 4 | One test of the whole | 5 | Medium to large |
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
- **`FORMAT` must not change before landing 2 is installed.** `brokkr install` lets the installed brokkr
  install the new `brokkr-cargo` first and then build the new brokkr with it. With another `FORMAT` the
  second half is refused, and so is every command that waits in the queue. The root's tests would fail as
  well, since they use the installed front end.
- **A new version of the store's records does the same to waiting commands:** an older brokkr refuses
  records that are newer than it. Do without a new version where a column can stay unused or a table can be added. If one is
  needed, say so in the commit message, so that brokkr is installed while the queue is empty.
- When you are done, remove from "What is wrong today" what is no longer wrong, mark the landing as done
  with its commit, and take out of the `AGENTS.md` text what brokkr now enforces.

### Landing 1: repair the real faults

Step 1 without checkout identity, and step 2. Mostly `src/front/mod.rs`, `src/build_store.rs` and
`crates/build-store/`.

- **Replace only what was planned.** The rule to drop is the first statement of `retire_configured` in
  `closures.rs`. Without it `Settle::definition`, `definition` in `src/front/mod.rs` and the environment in
  `Work` and `attempts` have no use, so remove them. `build_variable` stays for `lane_part`, which keeps
  lanes with different variables apart. The rest of `retire_configured`, about selections of targets, stays.
  Afterwards `check -p x` with another `RUSTFLAGS` costs the other packages nothing, and an old build
  of an unselected package stays until it is planned again.
- **One-offs.** `PlannedSweep::owner` in `src/profile.rs` already makes a sweep ad hoc for `clippy --env`
  and for features on the command line. Two more reasons are needed:
  - A forwarded argument that changes the build, in every place that asks for an owner. `build_override` in
    `src/check_cmd/selection.rs` is close, but not the same question: it also reports a forwarded `-p` or
    `--no-run`, which only narrow, and it doesn't know `-Z`.
  - A build variable from the shell. Judge the environment brokkr was started with, not the child's, since
    brokkr sets some of these itself. A host that always sets one needs a place in the user-wide config, or
    all its builds are one-offs. If no key fits, add one.

  The budget must spare the owner that is really used, so `active_builds` in `src/check_cmd/phase.rs` has to
  agree. A one-off still examines and runs what it did before.
- **Compare with the config per checkout.** `store()` compares only when it first opens a target, with
  whichever checkout comes first. Compare when the governed checkout is first seen, and for no other, such
  as a fixture's workspace or a forwarded `--manifest-path`. `ConfiguredBuilds::of(None)` must mean "unknown"
  when there is no brokkr.toml. A brokkr.toml without `[[check]]` still has the default sweep. Key `STORES`
  by the resolved path. See first what the checkout identity fix has done of this.
- **Keep list.** `ConfiguredBuilds::list` adds a member check for every member. Add it only where the config
  gives that member one. Leave the doctest part as it is.
- **Eviction looks again.** In `budget.rs`, `Contents::of` reads what live attempts hold, and `apply` strips
  incremental state later in another transaction. Read it again inside that one, and skip what is held now.
  If an attempt has no plan yet, take nothing.
- **Check the plan before anything is retired,** both when an attempt ends and when a killed one is
  recovered: each unit once, no edge or root to a missing unit, programs that refer to units, paths inside
  the directory the attempt was given, and roots that the request's packages and operation allow.
  `Settle::roots` skips what it doesn't know, and must not. A bad plan is an error that changes no
  record. In recovery it counts as no plan. This needs no change of `FORMAT`.
- **Trash.** `fit` queues the other stores only if something was evicted. Queue each one it opened, also
  when `enforce` returns early or fails.
- **Lost records.** `records::open` can start over, and collection then knows nothing of linked programs and
  documentation. When it has started over and no attempt lives, move the whole owned `target/` to the trash.
- **Old modification times.** Write the test first: change a test's body, keep its name, put the old time
  back, and see the old program pass. What cargo's code says about the switch:
  - It takes `-Zchecksum-freshness` and `build.fingerprint = "content"`. One without the other does nothing.
  - The method is part of the recorded fingerprint, so the first build with it compiles everything once.
  - It passes `-Z checksum-hash-algorithm=blake3` to rustc, so it needs a nightly compiler. With another one
    leave it off, and say in the docs what that means.
  - Files of registry crates aren't tracked, so only the project's own code is hashed.
  - Until landing 5, plain cargo in `run`, `install` and the launch probe must get the same two settings, or
    it compiles everything again. `front::pins` is where they meet. As variables they would also reach tests
    and build scripts that start cargo, so arguments may be better.
  - It must not make the run a one-off.

  Then measure a check that rebuilds nothing in a large project, before and after, and write down
  the cost here. If it is too high, or the two cargos can't be made to agree, leave the switch out and
  compare contents in brokkr instead. Documentation, build scripts and files that a macro reads: compare
  or build again where cargo knows the file, and state in `reference/cargo-front.md` what is left.
- Put the text from "What to tell agents" into `AGENTS.md`, without what this landing made untrue. It may
  not refer to this file.

Done when each row of "What is wrong today" that these parts cover has a test, and a check with nothing
changed rebuilds nothing.

### Landing 2: test the tree's own front end

Step 3, and from step 8 the front end's name. Nothing here may change `FORMAT`.

**Side by side first.** Later landings need it installed.

- `brokkr install` also puts the front end beside itself under a name with a compatibility id, and
  brokkr looks for its own id before it looks for plain `brokkr-cargo`. The id is made at build time from
  the contents of `crates/build-plan/`, `cargo-front/src/`, the pinned cargo and what sets its release
  channel. No commit goes into it: that would miss uncommitted edits and change for nothing.
- Without its own id brokkr takes the plain one, judged by `FORMAT` as today. A brokkr that was installed
  by an older one, or by hand, has only that.
- Another front end must stay as long as a waiting brokkr may want it. Remove old ones by age.
- `src/stray.rs` and the rustc guard know the program by its name. `brokkr version` shows the pair.
- Test it: with a front end of another `FORMAT` installed as the plain one, a brokkr that has its own
  still builds, and can install the new pair.

**Then one workspace, as a trial.** It worked if all of this holds:

- brokkr compiles with cargo's version of rusqlite (0.42, brokkr has 0.44), and one lockfile resolves.
- `CFG_RELEASE_CHANNEL` reaches cargo's build from the root. It is set in `cargo-front/.cargo/config.toml`,
  which cargo reads only from that directory.
- `brokkr install` run by the brokkr of landing 1 still works on the merged tree. That one refuses
  `bootstrap_cargo_front` unless `cargo-front/` is a workspace of its own (`install_selection` in
  `src/runnables.rs`), so the config would have to use `[bin] install` with both packages instead. A host
  without a usable front end must still have a way in, which `src/main_parts/self_install.rs` and
  `docs/commands/run.md` describe today.
- A check in the root isn't much slower when nothing changed.

Then `build_packages = ["brokkr-cargo"]` on the check sweep builds it, and tests find it in
`BROKKR_TEST_BIN_DIR`. If one of these fails, keep two workspaces and let the root check run the second one.
A nested brokkr can't take the lock that its parent holds, so that has to happen inside the one command.
Write the result of the trial into `reference/cargo-front.md`.

**Then the tests.**

- Root tests use the tree's front end, fail if it isn't there, and say which one ran. No search of `PATH`.
- A test that reaches a target directory, store list, home or budget outside its scratch is refused. The
  lock and the guard stay those of the host. A nested brokkr with a private home is already kept out
  of a store in use (`admit` in `crates/build-store/src/lib.rs`).
- Shared fixtures get a `[workspace]` of their own.
- Compare the keep list with what `src/check_cmd/graph_cmd.rs` plans, over a set of configs: sweep, part,
  operation and targets, both ways. It has to compare before the front end is asked, so that it
  compiles and plans nothing. The graph leaves out fixture lints and the listing of a complete claim, and
  the keep list has more for doctests on purpose. Name such exceptions one by one in the test.

Done when a deliberate fault in `cargo-front/src/` turns the root's `brokkr check` red.

### Landing 3: say why something was built

Steps 4 and 6. **Needs landing 2 installed on every host that will install this one,** since the outcome gets
new fields and `FORMAT` goes up.

- **Reasons.** Cargo has them as data, without reading its text: `LogMessage::UnitFingerprint` has the unit's
  index, which is the plan's, whether it was new, stale or fresh, and the cause. It comes for documentation
  and build scripts too. `create_bcx` in `cargo-front/src/build.rs` gets no logger today. Give it a
  `cargo::util::BuildLogger` that is made with a copy of the build config with `timing_report` set. In the real
  config that would write an HTML report. The type of the cause is private to cargo, but it serializes.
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
- **Documentation variants.** Cargo names the directory of a documentation unit by package only, and the files in it
  by target. So variants share the fingerprint, the cached messages and `doc/CRATE/index.html`, whose time cargo
  compares. `stamp_outputs` in `src/rustdoc_check.rs` writes that placeholder. Cargo stays unpatched. One way: the
  front end keeps these files per unit, puts the right ones in place before cargo judges the unit, and saves them
  after. `files.metadata(unit).unit_id()` in cargo tells variants apart. The pages of a real `cargo doc` must not pass
  for a placeholder, or the reverse.
- The store must know the new files, so that they are kept, measured and collected with their unit.
- No sweep is skipped, and a warning that was cached is printed again, under its sweep.

Done when documentation in two variants, A then B then A, does nothing the second time and still prints
both variants' warnings, and history shows documentation. Measure straumr's documentation phase before and after:
it was about 21 s.

### Landing 4: one test of the whole

Step 5. It uses the tree's brokkr and front end from landing 2, and the reasons from landing 3. It has to exist
before landings 5 and 6, which change everything it looks at.

- A Rust test in the root's suite, with a workspace, home, target and store list in its scratch directory.
  `tests/support/mod.rs` runs a nested brokkr that way. Keep the workspace very small, but give it: two members that
  resolve differently in two sweeps, a build script, a shared dependency, documentation with a warning, a doctest, a
  program that a test starts, and a second checkout.
- Compilers are counted by a wrapper that the test owns, and never by the outcome.
- For rule 4 the expected files are those of each configured build made alone in an empty target.
- Don't fill a real disk. `enforce` takes the function that reads the free space, and a small `max_bytes` in
  a private user config reaches eviction through the whole command.
- The generator doesn't make an edit with an old time by accident. That is a case of its own, and passes since
  landing 1.
- Print the seed and the steps when it fails. The fixed seeds should add well under a minute to the
  check. The long random run is a script in `scripts/`, which nobody needs to run for a green check.
- Prove it with deliberate faults, each caught by the rule it breaks: a build missing from the keep list, wrong
  targets there, a plan without an edge, collection that ignores a live attempt, documentation variants that share
  files again, a sweep that isn't run.
- Faults you find and can fix in place, fix. Larger ones become a named exception and a row in "What is wrong today".

Done when the fixed seeds are part of `brokkr check` and each deliberate fault is caught.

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
