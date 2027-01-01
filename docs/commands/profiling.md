# Build profiling

Run `brokkr profiling` to find empty integration tests and test helpers
that depend on the library under test. Use `brokkr profiling fanout` to
see which targets a change exposes. Both commands plan a full Rust check
without compiling. The examples show how to select a profile or change.

## Test costs

The report counts distinct compiler outputs for the default check profile.
Use `brokkr profiling --profile NAME` to select another profile. Add
`--details` to see features, platform, Cargo hash and every sweep and
operation that requests each output.

Each empty test row names the package and integration target. Look for
`check-test` work even when no lane runs that program. A `test` output
also needs a link. Dev externs count distinct direct dependency names
from dev declarations across the affected outputs. Other targets can
use those dependencies too.

For a crate gated only on positive package features, copy the suggested
`required-features` into its `[[test]]` entry in `Cargo.toml`. Keep the
existing name and path. For example, for `tests/network.rs` with
`#![cfg(feature = "client")]`, you can add this entry.

```toml
[[test]]
name = "network"
required-features = ["client"]
```

Cargo requires every listed feature. Alternatives, negation and platform
conditions need separate review. A missing feature can disable the file
even if brokkr can't resolve a platform condition. Other sweeps of that
target can still appear under unknown. A file with no items can be an
intentional placeholder.

The other feature gates section lists positive feature requirements
missing from the manifest where no planned output proves empty. Check
these before adding a sweep. The empty count excludes them. The request
count sums sweep and operation pairs per empty output.

Brokkr reads crate attributes and assumes Cargo supplies the feature
flags. It doesn't expand macros or infer test counts from item names.
A custom harness or unreadable source leaves the answer unknown.
A check listing tells you which tests exist for a build. A filter can
select none of them. Profiling neither runs programs nor reads past
selections.

Each helper row starts at a library unit test. Follow the dev edge and
then normal dependencies back to the ordinary library. Compare the two
output counts. The separate builds can give you distinct types and
statics. A mixed edge also has another dependency kind. Removing its dev
declaration can leave the path intact.

Brokkr sorts empty targets by output count and helpers by ordinary
library count. Different rows can share work. Check history doesn't
measure seconds per compiler output.

## Choosing a change

Run `brokkr profiling fanout` without a package to see the eight highest
scores. Dev-only counts compiles that depend on the change only through
the consumer's dev-dependencies. The score multiplies that count by source
commits in the last 90 days. With unknown history, the score is the
dev-only count. Zero commits give a score of zero.

The `Consumers` column counts distinct packages with dev-only exposure.
`All compiles` includes every exposed compile. Ties go by dev-only count,
then all compiles, then package name.

Give a workspace package name or a unique suffix after a hyphen. An exact
name wins. The summary shows every dev cut and up to eight other groups.
Use `--details` for all groups, direct branches and compiler outputs.

For example, compare a library change with an edit to one integration test.

```sh
brokkr profiling fanout
brokkr profiling fanout google
brokkr profiling fanout sync --target test:attachment_lifecycle
brokkr profiling fanout google --profile edit --details
```

The default assumes a change common to all compiles of the library,
including its unit tests. For a package without a library, it assumes a
change to all its programs. Use `--target KIND:NAME` for a single Cargo
target. The kinds are `lib`, `bin`, `test`, `example`, `bench` and
`build-script`. A file can belong to more than one target.

Brokkr uses the default check profile unless you name one with
`--profile NAME`. It includes the builds in `check --graph` for that
profile, even on a prose-only change. It leaves out fixture lints and
extra builds to list tests for a complete claim. Like `check --graph`,
it plans in scratch space. It leaves the workspace lockfile and stored
builds alone. Cargo can still fetch dependencies.

## Reading the report

Each compile counts a distinct compiler output. Several requests can
share it. In a package report, the first count covers the whole change.
Consumer rows divide those outputs into groups. Brokkr counts script
runs, documentation and doctest nodes separately. It can't predict
rebuilds from build script file watches or files a macro reads. A star
in the ranking marks a package with a build script.

A single cut removes the only path by dropping one dev-dependency.
A joint cut needs all the listed dev branches. A normal dependency still
supplies a path when you remove its dev declaration. The library can
also have the dependency even if its tests don't use it.

In `--details`, a vertical bar separates direct branches. Brokkr shows
one shortest path per branch in each plan. A normal path back means the
dependency itself reaches the consumer's library. Each output lists its
target, mode, platform, Cargo hash and the requests that reach it.

Counts for different changes overlap. Keep the feature selection in mind.
A dev declaration can request features that other declarations also enable.
Removing a declaration can change the resolution. Moving a test still
requires compiling it somewhere. The report estimates neither savings nor
elapsed time.

Git counts non-merge commits touching the package's `src/` in the last
90 days on the current history. It doesn't follow renames. Missing source
directories, shallow clones and unavailable history give `unknown`.

## Checking who uses a dependency

For dev cuts, read `63/64 unused` as 63 targets whose every exposed
variant reported that dependency unused. Brokkr names exceptions
and marks conflicting reports. The missing count includes targets
missing even one report.
If another group in the package lacks a report or has an exception,
brokkr qualifies an otherwise unanimous result. Use `--details` for
individual hints, including dependencies that survive a dev cut.

A compiler report that omits the dependency means `not flagged`. Without
a matching report the answer is `unknown`, including before the first
build. A helper's report says nothing about which of its own dependencies
the caller needs.

The cache can predate your edit. Macros and imports for linking can affect
the answer. Check the source and test coverage before changing a manifest.

## Refusals

Like `check --graph`, profiling skips the check's dependency inventory.
A missing crate for another platform can stop a check even when profiling
prints a report. For a selection error, check the package and target names
in the selected profile.

| Message | Cause | Fix |
| --- | --- | --- |
| `graph inspection requires an up-to-date Cargo.lock` | Cargo needs to create or update the lockfile. | Run a check first. |
| `unknown workspace package` | No member matches. | Use a workspace member name. |
| `ambiguous workspace package` | Several names match. | Give the full name. |
| `no such compiled target in this check` | The profile omits the target or the name differs. | Check the target kind and name in the selected profile. |
| `unsupported binary dependency` | Cargo may use a binary as a build input. | Choose a profile without that dependency. |
