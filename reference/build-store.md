# The build store

`crates/build-store/` keeps what brokkr's builds write in a cargo target
directory, and decides how long. This page has its rules, what callers must do,
and why it is built this way. Read it before changing the crate,
`src/build_store.rs` or `src/snapshots.rs`.

The store takes requests for the cargo front end (`reference/cargo-front.md`)
and reads the plans it writes. Every build goes into a store through
`src/front/`, and `clean`, `env` and `serve` use it too.

## Why cargo's target directory isn't enough

Cargo keeps every variant of every unit it has ever built. A changed feature or
dependency makes new variants of all that depend on it, and nothing says which
of the old ones a later build needs. The store records what each build needs,
from the plan, and drops the rest.

## Layout

A store is `TARGET/.brokkr-build/`, with links in `TARGET` resolved:

| Name | Holds |
|---|---|
| `.brokkr-build-store` | The marker that brokkr made the directory |
| `target/` | Shared Cargo directory and base for recorded paths |
| `target/.checkouts/TOKEN/` | Cargo directory for one checkout |
| `owner` | Device and inode of the global lock while the marker is locked |
| `records.db` | Attempts, unit directories, closures and obligations |
| `attempts/TOKEN/` | Request, plan and outcome of one attempt, and its locks |
| `trash/` | Batches that wait for deletion |

brokkr deletes nothing outside this directory. It refuses a directory of that
name without the marker, as `src/isolated_target.rs` does for its caches.

## Copies of a workspace

Cargo hashes local package paths relative to the workspace root.
Two checkouts can therefore share a unit hash even when their sources
differ. If both sources predate the first build, Cargo can accept the
first binary in both trees.

The checkout is the workspace root Cargo reports for the selected
manifest. Before Cargo builds, brokkr reserves the name, version and
workspace-relative directory of each local package. Resolving metadata
with all features includes optional and transitive path dependencies
outside the member list. For sources outside the workspace Cargo uses
the absolute path, so two workspaces can share the same source.

The attempt reserves these keys in its starting transaction. A test lane
can reserve earlier to set its program search path. A checkout that
overlaps another in the shared directory gets a private directory and
keeps it even if the first checkout goes away.

Schema version 6 keeps the paths and closures from versions 3 through 5.
Old selections gain evidence of which packages the config asked for when
brokkr next builds them.
After settling interrupted attempts, brokkr reads the package IDs in each
closure to recover shared reservations. This includes packages built only
as dependencies. For old working directories it also checks enclosing
workspace manifests, in case a copy runs first.
It looks for the governing config in the recorded directory and its parent.

When Cargo identifies the workspace's members, brokkr combines their old
checkout records under the workspace root. It keeps the shared build
whichever directory ran first. If a copy needs a private directory, it
keeps the root's or adopts one from a member. Collection removes redundant
private directories once no attempts remain.

Private paths include the prefix below `target/` in every record. The
same collection and budget therefore cover both directories. Collection
scans each Cargo directory for unrecorded units. Once no attempts remain,
it releases missing checkouts' names and moves their private directories
to the trash, including files Cargo shares between units. To recognize a
replacement at the same path, brokkr records the checkout directory's
device and inode, plus its creation time where available.

## What a build proves, and what that needs

These terms are used in the code:

- **Root**: one cargo target in one mode for one platform, such as the unit
  tests of one library.
- **Obligation**: a root of one sweep and operation in one checkout.
  Configured obligations also name the directory of the governing
  `brokkr.toml`, or the empty string without a config. A sweep
  that resolves each package alone has a *part* for each package. Profiles
  that set different build variables also get separate parts. Runtime settings
  such as `RUST_LOG` share a part.
- **Closure**: the unit directories a root needs, itself and all it depends on.
- **Attempt**: one run of the front end, from before it starts until nothing
  uses what it built.

A unit directory lives while a closure or a live attempt has it. No rule
compares names of units, so two sweeps that need two variants keep both.

## What replaces a closure

`Attempt::finish` applies the plan, whether the build passed or not. A
dependency that has left the graph isn't needed by the next build either, and
most checks fail, so waiting for one that passes would keep dead builds for
hours. The rules are these:

- The roots in the plan get new closures.
- Changing compiler, flags or features for a selected package leaves
  unselected packages alone. A plan widened for link-time optimization
  covers the whole domain. A later plan for the full configured package
  and target sets can retire the extra roots even if it no longer widens.
- A root is gone when no selection of targets has it any more. The store
  records which selections have had a root in their plan. One takes its root
  back when it is planned again for the whole domain, or for the whole package,
  and the root isn't there.
- For configured builds, the census says which selections the config asks
  for. Any other selection is a narrowing, such as one test by name. When
  brokkr plans a configured selection whole, it drops roots that only
  narrowings or former selections asked for.
- For each package among the plan's roots, an ad hoc build replaces earlier
  invocations' matching selections for the same checkout, command, sweep,
  part and operation. Selecting one test leaves the other tests alone.
  The part includes a digest of undeclared inherited build variables,
  including their values.
- Collection drops ad hoc roots seven days after their last plan, whether
  or not the budget calls for eviction. Live attempts still hold their units.

A configured sweep can have several selections of targets. Within the same
part, a check can take all tests and `brokkr test` one of them. Targets only
pick roots, so the selections share a root's closure. The store sorts
and deduplicates names within each target kind before hashing a selection.
A narrow selection leaves the other selections' roots alone. There is one
exception. For everything but tests, cargo lets dev-dependencies take part in
resolving features only if the selection has a test, example or benchmark. The
same root then has other units, so it is two obligations, and both are kept.

`Store::reconcile` takes a census: every build the config asks for, as sweep,
part, operation, packages and targets, whichever command makes it. It drops
missing configured obligations only for that workspace and config. A census of sweep
names alone would keep the builds of a package that left an `alone` sweep,
or of an operation a sweep no longer does.
The census uses the configured package and target sets before command-line
filters. Removing a member from a workspace sweep or its support list can
therefore retire its roots while the member still exists.

The front end can build more than those sets predict. For example, with
link-time optimization a request for one member can build every member's
tests. At settlement the store records the configured package set's digest
beside the target selection for each root in the plan. For target filters
without an exact match, it records a digest of all the package and target
sets for that sweep, part and operation. An unchanged selection keeps every
root the plan needed, even across unrelated checks. A plan-only request
adds no evidence and replaces no closures.

The store still drops roots of missing targets and checkouts. When it
collects an idle store, it also drops configured builds whose recorded
directory no longer has a `brokkr.toml`. This needs no census. An error
checking the path leaves the builds in place.

Only the workspace that contains the invocation root gets a census, once
per resolved store path. Without a project config brokkr skips the census.
A config without sweeps still has the default sweep. The member check
contributes only the members and production targets the phase admits.

A sweep whose features changed in the config
keeps its old closures until it is planned again, since only a plan can say what the
new ones are. That is one closure for each root, and not one for each edit.

## Attempts and recovery

Before recovery, collection or a build, `Store::open` takes a shared flock
on the store marker for the life of the store handle. `Store::for_budget`
does the same for other stores before eviction. Observers such as `env`
use `Store::existing` without reserving the store. They skip older schemas.
Only an admitted writer may upgrade the records. Clean checks for records
before opening the store for maintenance, so it can upgrade an old store.

Even a read-only SQLite connection can create or change a shared memory
file. Listings open a private copy of the database and its write-ahead
log. They check both files for changes during the copy and pin the read
transaction before removing the copy's directory. The CLI puts the copy
in its per-user state directory when available, otherwise beside the
store. Size advice uses the open store connection when the command has
one. Closing a separate file descriptor for a copy could release the
process's SQLite locks.

An exclusive flock on the directory serializes admission through the
downgrade to shared mode. The first opener can lock the marker exclusively
and writes the device and inode of its held lock descriptor to `owner`
if the file does not already match.
Other openers compare their lock with that identity. A mismatch refuses
access immediately, since a nested command might otherwise wait for its
parent. After the last handle closes, the next opener can replace the
identity even if the previous process died.

The target directory reap checks each candidate's nearest enclosing store on
both process scans. Under the directory gate, `may_reap` ignores `owner`
when the marker is free. When the marker is busy, only a match with the
fresh holder's lock descriptor allows the reap. A previous command can
still hold the marker while writing history after releasing the global
lock. Waiting for that marker could leave a later command's orphan
holding Cargo's directory lock.

The reap retries gate contention and propagates probe errors before the
command starts work. Clean uses the stricter `idle_store` for isolated
leaf removal. It requires an idle marker and idle attempt directories
even for the same global lock. It keeps the gate during removal. Both
probes rely on the store layout.
A profile symlink that places a Cargo lock outside the store can hide
its association with the store.

Before starting the front end, brokkr records the attempt and locks
its `owner` file. Recovery skips attempts whose owners still hold that
lock. This allows parallel builds under one hold.

Before reading its request, the front end opens the attempt directory
and takes a shared flock. It keeps that descriptor close-on-exec. A
helper that a compiler wrapper or build script starts can keep running
without delaying this build or a later one.

Cargo releases its directory locks between planning and building.
Another attempt can also hold the same profile's locks. The attempt
lock identifies the front end throughout both phases and the gap.

On both scans the target reap accepts a shared flock on the attempt
directory before Cargo takes a lock or between phases. It compares the
grant's device and inode with the directory in the marked store. The
executable must match the file brokkr would launch by device and inode.
Its sole argument must name the request in that directory. The reap
probes the existing attempt owner file without creating it. Only a free
owner lock qualifies, subject to the same destination, store and process
checks as a Cargo lock.

Recovery checks all recorded unfinished attempts without owners before
settling the first plan. It checks each directory again in case its
owner died during the scan or the store lost its records. Both passes
share 3s to take exclusive locks. A busy directory stops recovery before
collection. An open store repeats the check on unfinished attempts before
starting a build or collecting.

Before settlement, brokkr checks the index of every unit, root, dependency
and outcome entry. It checks reachability, the domain counts, the selection,
root operations and packages, and compatibility with explicit target
selectors. Plural test and bench selectors can include other target kinds.
Unit directories must match Cargo's package and hash layout under the
reserved directory. No unit in a plan can contain another. The attempt
keeps the workspace member names it was given so recovery can check them
after a manifest edit. Doctest sources and process working directories
can be outside the reserved directory.
A bad plan fails the command before any closure changes. Recovery treats it
as missing. The check cannot infer an omitted edge or root when the
remaining graph and counts agree.

Under the exclusive lock, brokkr removes the request if there's no plan.
This prevents a late start if the owner died before the front end took
its lock. A plan proves that the attempt's only front end already read
the request. Recovery needs that request to settle the plan.

If the front end dies too, a hidden build script can still write during
recovery. The process scan can reap it only where it's visible.

The result is committed before the attempt's files are deleted. If brokkr is
killed in between, the next one finds an attempt that is settled and deletes the
rest. The other way around, the old closures would survive and the new work
would be collected.

A killed rustc leaves files under random names, which would otherwise pile up. So
settling notes which units a killed build didn't finish, and the next
collection clears all but their incremental state. It leaves a unit alone that a
live attempt has planned, since that may be building it. A unit counts as finished
when its fingerprint file isn't empty, as cargo empties it before the work.

Attempts can be live side by side, in one process or in several under the same
hold. Until an attempt has a plan, anything on disk may be what it needs, so
nothing is collected. brokkr releases planning attempts as soon as it reads
their plans. It releases build attempts together and collects once per store.
A live attempt also holds the names outside its units' directories, since it
may be writing them.

## Collection

`Store::collect` lists the unit directories on disk and takes every one that
nothing holds. It doesn't go by the records alone. If the front end stops on a
hash it didn't plan, cargo has already made empty directories that no plan has.
When the records start over, the schema transaction marks a reset pending.
Recovery waits for the attempt directories to drain before moving the
whole owned `target/` into the trash. This includes links, documentation
and shared files that the lost records can no longer identify. A live owner
stops the reset. Recovery retries it at the next open.

A directory on disk counts as a unit's only if it is where cargo puts units and its
name can be one of cargo's hashes. A crate may be named `build`, and its
documentation then looks like a profile's build directory.

Cargo also links some outputs to a name outside the unit's directory, such as
`debug/app`. Variants share that name. When a unit is collected, the link goes if
no living unit uses the name, or if the file there is the dead unit's. The link
would keep the space otherwise, and cargo makes a missing one again. `discard`,
which `clean --cargo` uses, follows the same rule.

A lint-only documentation check holds both Cargo's shared directory and a private
sibling for each variant. The plan names both before compilation. Each
closure owns the variants it uses, so removing a sweep can free its
records even when another sweep still documents the same package.
The store measures both directories at settlement.

The store charges `doc/CRATE/` and `doc/src/CRATE/` to each variant that
uses them, including a lint-only placeholder. A private check and a
shared render can both own the same paths. The store collects each path
with its last owner.

Not collected are the files all units share: cargo's `tmp/`, where tests write
what they like, and the common files in `doc/`. The budget doesn't count them.

## Deleting after the lock

Dead directories are renamed into a batch in `trash/`, which takes no time that
others would notice. `dispose` deletes batches after the lock is released.
Whoever deletes a batch locks its directory. A batch is filled under another
name, so a deleter never sees half of one.

`main` calls `build_store::dispose` after the command's verdict is printed. If
brokkr is killed there, the next command that opens the store goes on.

## The budget

`enforce` applies a limit on the size of all stores of the host, and a floor
under the free space of their filesystems. `src/build_store.rs` lists the stores
in `~/.brokkr/build-stores` for this. Waiting deletions count as used space. The
limits are the user's alone: one project's config must not evict another's builds.

When a limit is crossed, every store is first recovered and collected. What is dead
already must not cost a build that lives.

Every store opened for the budget joins the disposal queue, even if
collection alone suffices or enforcement fails. Before moving incremental
state, the write transaction reads the live plans again. An unresolved
attempt or a changed database cancels that store's eviction. The budget
reports any remaining shortfall.

Roots go by when they were last planned, oldest first, their incremental state
before their builds. Only directories that no younger root needs are taken, so
taking an old root rarely frees all of it. The recorded sizes are used, and only
units that an outcome says were compiled are measured again.

At the first compilation, `enforce` spares the requested build and every
sweep selected for the check or named test, including ad hoc builds under
another profile. Clippy and rustdoc register their own phase names. The test
phase of a check registers as `check`. The command registers fixture variants,
launch peers and programs in a stack operation under their own checkout paths,
since one store's budget check can evict builds from another. Eviction waits until
the space is free. Planning alone triggers neither eviction nor the disk gate.
After a build, the deletions wait for the lock.

`src/disk_gate.rs` refuses a build under a free share of its own. Before a build,
the floor is at least that share, so the gate never refuses what eviction could
have helped.

## Test stores

Unit tests open their own stores in the scratch allocator's run directory.
They bypass the host list and budget. A nested CLI gets a scratch root
from the integration harness through `BROKKR_TEST_SCRATCH`. Its home,
checkout, target, store list and listed stores must stay under that root.
The check resolves existing ancestors before creating a directory,
listing a store or starting maintenance.
A private home gives the nested CLI a separate lock. Store admission
still applies.

### Checking build sequences

Run `brokkr test build_sequence` for the fixed cases in
`tests/build_sequences.rs`. The root check runs the same cases. For a
longer run, use `python3 scripts/build-sequences.py`. Pass `--count N` to
choose how many sequences to run, or `--seed N` to replay a printed seed.

The fixture's compiler wrappers count compilations and documentation runs.
They exclude compiler probes and the rustdoc process that runs doctests.
The tests, doctest and program append their identities, feature state and
build script value to a file. Each command has an expected exit status and
list of records. A skipped sweep fails even if a cold run skips it too.
The full checks also compare compiler counts. An integration test with
a Clippy warning must fail on both a cold and a warm check.

The inventory case builds the library alone in each of two fresh workspaces. It
compares the union of the relative file paths with a check of both sweeps.
It disables incremental compilation because Cargo chooses new session names.
The comparison includes fingerprints and links. It checks names, not bytes.

The interruption case runs collection from the compiler wrapper while
the front end waits for that compiler. It checks the dependency edge
and library on disk, then signals the front end through a process file
descriptor. This puts the interruption at the same point under load.

### Measuring an upgrade

Run `brokkr test build_sequence_upgrade` to see compiler counts or the
reason for a skip. The root check runs the same test and shows failures.

The test takes the first executable `brokkr` in absolute directories on
`PATH`, excluding the binary under test by device and inode. It skips if
it can't find an installation with a usable front end. Before building,
it also skips a newer installation. Evidence includes a higher build
generation or build schema in `--version`, or a stamped commit that
local Git history shows descends from this checkout's HEAD. Missing
version fields count as zero. Without evidence of a downgrade, the
test proceeds.

Each command gets its own checkout, home and target directory. The
four cases run concurrently.

- `check`
- `clippy -p app`
- `test -p app`
- `run app --release`

The installed CLI runs the command cold. The tree runs it twice against
whatever the installation left, then once with an empty target directory
to check the compiler wrapper. Both cold runs must record compiler calls.
Every command must succeed and run the expected programs. Once measurement
starts, any failure fails the test.

The cost sums compiler calls on the first tree run of each command.
It includes Clippy and excludes probes, build script executions and
documentation. The commands can build some of the same units. The total
describes this fixture alone. The second tree runs must always cost zero.

For an intentional loss, advance `build.generation` in the repository's
`compatibility.toml`. Give the cause in `build.reason`. The build embeds
the file and the upgrade test requires a reason even on a skip or a zero
count. Keep it there after installation. A higher generation covers all changes
since the installed version, including unrelated regressions. The report
gives the measured cost and the latest reason. It can't attribute
individual calls to that reason.

Advance `coexistence.generation` independently when an old command
can't safely finish alongside the new installation. Give the cause in
`coexistence.reason`. Consider queued starts as well as shared formats.
For example, a queued supervisor launch that needs the old executable's
pathname can fail even if every record format stays the same.

When the shared format test fails, decide both questions before updating
the expectations. Include the plain front end in that decision. A versioned
name alone can't guarantee which executable a waiter will find. Keep the
declaration within 4096 bytes and each reason on one line.

## Pins are copies

A served program outlives the build. `pin_libraries` copies the shared libraries
on its search path, rather than holding their directories in the store:

- A build script may overwrite a library in place, so neither a held directory nor
  a hard link would keep the bytes.
- The copies belong to the generation and go with it, so the store needs no
  record that could outlive a server.

A unit's directory is copied whole, with links that stay in it, because a library
may find others relative to itself. Of a profile's directory only the shared
objects at its top are copied, because everything else built there is below it. A
directory counts as cargo's if it or one above it has a `CACHEDIR.TAG` that says so.

A copy at the start of the server would be too late when the command builds another
program first. `src/serve/libraries.rs` therefore captures a program's libraries
as soon as it has been probed, and the generation copies them from there. A once
step runs with the captured ones. A peer's pinned path, which a step may write into
a config, is only a path, and whoever starts it later has to give it libraries.

`brokkr build` snapshots are copies too, in the project's `.brokkr/artifacts/`.
`src/snapshots.rs` expires them by the modification time of their directory, which
each hand-out renews.

## What a caller must do

A command that builds does this:

1. Take brokkr's lock, and open the store with `build_store::open`.
2. Reconcile it with the config.
3. Call `build_store::fit` with `When::Before`.
4. Begin an attempt with all local packages and their membership. It
   fills in the request's paths, so set the rest first.
5. Start the front end, and finish the attempt however that ended.
6. Release the attempt when nothing runs from its directories any more.
7. Call `fit` with `When::After`.
