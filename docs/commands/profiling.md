# Build fanout

Use `brokkr profiling fanout` to find which targets a library change makes
Cargo compile again. The command plans a full Rust check without compiling.
The examples select a change. The report and refusals explain the results.

## Choosing a change

Run without a package to rank both changed packages and consumer groups.
Each list shows up to eight entries. Give a workspace package name or a
unique suffix after a hyphen to include its smaller dev-dependency groups
too. An exact name wins. The summary shows dev branches and one other
path per group. Use `--details` for every group and path.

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
extra builds to list tests for a complete claim.

## Reading the report

The first number counts distinct compiler outputs. A test that compiles
under three resolutions for both Clippy and test can account for six.
`--details` lists every output with its target, mode, platform, Cargo hash
and the requests that reach it. Script runs and documentation appear
separately in a package report.

Read each consumer row as a set of paths to the changed package. A
vertical bar separates branches. A single cut removes the only path by
dropping one dev-dependency. A joint cut needs all the listed dev branches.
A normal dependency still supplies a path when you remove its dev
declaration. A normal path back means the dependency itself reaches the
consumer's library.

Counts for different changes overlap. Keep the feature selection in mind.
A dev declaration can request features that other declarations also enable.
Removing a declaration can change the resolution. Moving a test still
requires compiling it somewhere. The report estimates neither savings nor
elapsed time.

Git counts non-merge commits touching the package's `src/` in the last
90 days on the current history. It doesn't follow renames. Missing source
directories, shallow clones and unavailable history give `unknown`.

## Checking who uses a dependency

Each direct dependency has a line of cached compiler hints. Read
`63/64 unused` as 63 targets whose every exposed variant reported
that dependency unused. Brokkr names exceptions and marks conflicting
reports. Use `--details` for the full list and each output's answer.

A compiler report that omits the dependency means `not flagged`. Without
a matching report the answer is `unknown`, including before the first
build. A helper's report says nothing about which of its own dependencies
the caller needs.

The cache can predate your edit. Macros and imports for linking can affect
the answer. Check the source and test coverage before changing a manifest.

## Refusals

The command reports planning errors as a check does. For a selection
error, check the package and target names in the selected profile.

| Message | Cause | Fix |
| --- | --- | --- |
| `unknown workspace package` | No member matches. | Use a workspace member name. |
| `ambiguous workspace package` | Several names match. | Give the full name. |
| `no such compiled target in this check` | The profile omits the target or the name differs. | Check `brokkr check --graph` for the kind and name. |
| `unsupported binary dependency` | Cargo may use a binary as a build input. | Choose a profile without that dependency. |
