# Counting compiler outputs

`src/check_cmd/fanout.rs` models the compiler work exposed by a change.
Selection defines the graphs. Reachability and output identity determine
the counts. The report describes paths through the current resolution.

## Selection

The graph walker in `src/check_cmd/graph_cmd.rs` has two consumers.
`check --graph` describes all profiles, counts equal lines and merges
blocks. Fanout takes the selected plans before those transformations. It
uses the effective check profile alone and forces Rust planning. Each
request keeps its sweep and operation even on a plan cache hit.

The front end has already selected the closure of the roots, including
any widening. Validation plans, extra inventory builds and fixture lints
aren't part of the walk. Package identity comes from Cargo metadata.
A package operand selects seeds only, leaving the check scope intact.

## Reachability

Build a reverse index per plan using its sparse unit numbers. Start at
every unit of the selected target kind and package ID, including the
library harness. For a target operand also match the target name. Follow
the reverse edges in breadth-first order and keep a shortest witness per
unit. Cargo adds the package binary to integration tests and benches so
they can run it. Skip this synthetic edge as Cargo does for fingerprints.
Refuse other binary dependencies because the plan lacks the artifact bit.

Keep synthetic library and build script edges. Count build, check and
their harness modes as compiler work. Count script runs separately by
directory and report rustdoc and doctest nodes as occurrences. A doctest
node doesn't represent a compiler call. Script file watches, build
overrides and files read by macros can change actual rebuilds.

## Output identity and cuts

After each walk, union reached compiler outputs by private unit directory.
Check package ID, target, mode, hash and output paths on reuse. A shared
directory can't identify a compiler output. Identical names and features
in different directories still count separately.

For each reached consumer inspect every immediate edge to a reached
dependency in that plan. Group equal sets of supplying branches by
consumer, dependency ID, extern name and path description. A dev-only
branch disappears when its declaration goes. A mixed edge keeps its
other kind. Test for a path back to the consumer library through normal
edges within the same plan. Show explicit dev feature requests that
also appear on the resolved dependency. This doesn't establish which
declaration caused a feature to turn on.

The union retains branches from every exposed occurrence. A cut applies
only when it removes every supplying branch. It assumes fixed resolution
and says nothing about orphaned producers, replacement targets or time.
