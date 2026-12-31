# The build store

`crates/build-store/` keeps what brokkr's builds write in a cargo target
directory, and decides how long. This page has its rules, what callers must do,
and why it is built this way. Read it before changing the crate,
`src/build_store.rs` or `src/snapshots.rs`.

The store takes requests for the cargo front end (`reference/cargo-front.md`)
and reads the plans it writes. `clean`, `env` and `serve` use the store. No
command builds in it yet.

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
| `target/` | Cargo's target directory for every build in the store |
| `records.db` | Attempts, unit directories, closures and obligations |
| `attempts/TOKEN/` | Request, plan and outcome of one attempt, and its lock |
| `trash/` | Batches that wait for deletion |

brokkr deletes nothing outside this directory. It refuses a directory of that
name without the marker, as `src/isolated_target.rs` does for its caches.

## What a build proves, and what that needs

These terms are used in the code:

- **Root**: one cargo target in one mode for one platform, such as the unit
  tests of one library.
- **Obligation**: a root of one sweep and operation in one checkout. A sweep
  that resolves each package alone also has a *part*, the package.
- **Definition**: a digest of everything that decides the obligation's units.
  It has the domain, cargo config, the variables the caller names, and the
  versions of cargo and rustc. The request's targets aren't in it.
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
- A new definition retires every obligation of the old one, in that sweep, part
  and operation. What the old compiler built is dead also for roots that this
  command didn't select.
- A root is gone when no selection of targets has it any more. The store
  records which selections have had a root in their plan. One takes its root
  back when it is planned again for the whole domain, or for the whole package,
  and the root isn't there.
- An ad hoc build retires the ad hoc builds of earlier commands of the same name
  in that checkout, but not those of its own command.

One sweep is built with several selections of targets: a check takes all tests,
and `brokkr test` one of them. Targets only pick roots, so the selections share
a root's closure, and a narrow one leaves the others' roots alone. There is one
exception. For everything but tests, cargo lets dev-dependencies take part in
resolving features only if the selection has a test, example or benchmark. The
same root then has other units, so it is two obligations, and both are kept.

`Store::reconcile` drops obligations whose sweep, package or target is gone from
the config, and those of checkouts that no longer exist.

## Attempts and recovery

An attempt is recorded before the front end starts, and its owner locks a file in
its directory for as long as it lives. If the lock is free and the record is
there, the owner was killed. `Store::open` then settles the attempt by its
plan. What the build finished is kept, since its closures have it.

For units a killed build didn't finish, everything but the incremental state is
deleted. A killed rustc leaves files under random names, which would otherwise
pile up. A unit counts as finished when its fingerprint file isn't empty, as
cargo empties it before the work.

Attempts can be live side by side, in one process or in several under the same
hold. Until an attempt has a plan, anything on disk may be what it needs, so
nothing is collected. The last one to be released collects.

## Collection

`Store::collect` lists the unit directories on disk and takes every one that
nothing holds. It doesn't go by the records alone. If the front end stops on a
hash it didn't plan, cargo has already made empty directories that no plan has.
Lost records are harmless for the same reason: what they described is
collected, and the next build makes it again. That is why unreadable records are
started over, and why commits don't wait for the disk.

Cargo also links some outputs to a name outside the unit's directory, such as
`debug/app`. Variants share that name. When a unit is collected, the link goes if
no living unit uses the name, or if the file there is the dead unit's. The link
would keep the space otherwise, and cargo makes a missing one again.

Not collected are the files all units share: cargo's `tmp/`, where tests write
what they like, and the common files in `doc/`.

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
in `~/.brokkr/build-stores` for this. Waiting deletions count as used space.

Roots go by when they were last planned, oldest first, their incremental state
before their builds. Only directories that no younger root needs are taken, so
taking an old root rarely frees all of it. The recorded sizes are used, and only
units that an outcome says were compiled are measured again.

Before a build, `enforce` waits until the space is free, and spares the sweep
that is about to be built. After a build, the deletions wait for the lock.

The floor is above the share under which `src/disk_gate.rs` refuses a build.

## Pins are copies

A served program outlives the build. `pin_libraries` copies the shared libraries
on its search path, rather than holding their directories in the store:

- A build script may overwrite a library in place, so neither a held directory nor
  a hard link would keep the bytes.
- The copies belong to the generation and go with it, so the store needs no
  record that could outlive a server.

Only shared objects are copied, with the links that lead to them. A profile's
directory also has every program built there. A directory counts as cargo's if it
or one above it has a `CACHEDIR.TAG`.

`brokkr build` snapshots are copies too, in the project's `.brokkr/artifacts/`.
`src/snapshots.rs` expires them by the modification time of their directory, which
each hand-out renews.

## What a caller must do

A command that builds does this:

1. Take brokkr's lock, and open the store with `build_store::open`.
2. Reconcile it with the config.
3. Call `build_store::fit` with `When::Before`.
4. Begin an attempt. It fills in the request's paths, so set the rest first.
5. Start the front end, and finish the attempt however that ended.
6. Release the attempt when nothing runs from its directories any more.
7. Call `fit` with `When::After`.

The variables in `Work::environment` must include all that change the units and
aren't in the request, such as `RUSTFLAGS`. A missing one makes the store keep
closures under a definition they no longer have.
