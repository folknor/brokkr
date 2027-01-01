# Counting compiler outputs

`src/check_cmd/fanout.rs` models the compiler work exposed by a change.
Selection defines the graphs. Reachability and output identity determine
the counts. The report describes paths through the current resolution.

## Selection

The graph walker in `src/check_cmd/graph_cmd.rs` has two consumers.
`check --graph` describes all profiles, counts equal lines and merges
blocks. Profiling takes the selected plans before those transformations. It
uses the effective check profile alone and forces Rust planning. Each
request keeps its sweep and operation even on a plan cache hit.

The front end has already selected the closure of the roots, including
any widening. Validation plans, extra inventory builds and fixture lints
aren't part of the walk. Package identity comes from Cargo metadata.
A package operand selects seeds only, leaving the check scope intact.

Both commands request locked plans from the front end. They skip the build
store's write path and the resolving metadata query that inventories
path packages. Each target directory gets a separate scratch directory.
For hints, a read-only listing maps unit directories to the recorded
shared or private target only when checkout path and identity match.
Dispatch releases the hold after planning and reading cached hints,
before Git history, reachability, ranking and output.

Each inspection marks its private request directory with the run token,
device and inode. The caller takes a shared lock before marking it. The
front end takes the same lock before reading the request. The next
inspection removes marked leftovers only if it can take an exclusive
lock immediately. It skips links and checks the directory identity again
at removal.

## Test costs

Bare profiling uses the same output identity and selected plans as fanout.
It reads workspace integration roots by target name and kind from Cargo
metadata. It checks the package manifest for `harness = false`. The
reader limits each manifest and root to 8 MiB. A read or parse failure
leaves that target unknown.

For each test or check-test output the classifier fixes `test` to true
and feature atoms to the unit's resolved features. The shared predicate
evaluator leaves platform and other atoms unknown. For `cfg_attr`, evaluate
the implication from the guards to the nested predicate. Combine the crate
gates with the disjunction of the top-level items' gates. An ungated item
makes the item part true. A root without items has its own classification.

A false result describes only the source under Cargo's features. Plans
lack the complete compiler flags and build script output, so the report
never recommends manifest edits. Each request keeps its explicit `--test`
patterns from the planned arguments. Match them against affected target
names before merging requests. Keep unresolved outputs separate with
their own requests. List uncovered positive feature terms separately
when no output for the target has a false result.

For each library test target, follow every external dev edge. Search
normal edges breadth first within that plan for all build and check units
of the consumer package ID and library kind. Keep a shortest witness per
ordinary output. Group by consumer ID, dependency ID and extern name.
Label custom library tests and unknown manifests separately. Integration
targets already use the ordinary library and don't establish a second
compilation of its source.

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
The dev-only ranking counts each output with a nonempty set of exclusively
dev branches once, including joint cuts. Consumer counts use package IDs.

## Cached compiler messages

Fanout reads under the command lock without asking Cargo to check
freshness. The selected unit directory identifies the variant. The
reader recognizes the linked Cargo's message cache layout opportunistically.
It inspects at most 64 entries in the private fingerprint directory and
requires a unique output file matching the target kind, name and harness
mode. It checks the completion stamp, feature set and declared extern names
against the fingerprint. A layout change can leave the result unknown.

The reader limits each regular file to 1 MiB and refuses leaf symlinks.
It accepts one complete `unused_extern` message with the expected lint
level and names from this unit. A missing, partial or mismatched record
gives no evidence. An empty list reports no unused externs. No diagnostic
text enters the report.

Each hint belongs to the direct extern name, even on a path through a
helper. Group by target kind and name within each consumer group. Report
disagreements across variants. Count a target with any missing variant
among those missing evidence. Summarize hints only for dev cuts and check
unanimous results against the other exposed groups of the same package.
The cache can be stale even when all checks match.
