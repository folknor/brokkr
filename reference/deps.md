# deps internals

This page records how `brokkr deps` is built: the phase model, the metadata
graph, the ccu shell-out and the publish-cycle walk. How the command is used
is in `docs/commands/deps.md`.

## Code layout

`src/deps/` holds one file per phase beside the shared model:

- **`mod.rs`**: the `DepsEvent` enum, serialized as type-tagged events, and
  `run()`
- **`phase.rs`**: the closed `Phase` enum, its gating classification and
  `PhaseOutcome`
- **`render.rs`**: the `Render` trait the text renderer uses per event
- **`duplicate_version.rs`**: blame-aware duplicate detection
- **`focus.rs`**: the `brokkr deps PKG` chain trace
- **`git_dependency.rs`**: Git source events and their compatibility fields
- **`path_dependency.rs`**: non-workspace path dependencies
- **`publish_cycle.rs`**: publication cycles among members
- **`workspace_dep.rs`**: unused `[workspace.dependencies]` entries
- **`native_code.rs`**: `links` and native build-dependency detection
- **`ccu.rs`**: the `ccu --json` shell-out behind `outdated` and `stale`
- **`package_list.rs`**: `--package-list`, the files `cargo package` ships

`Command::Deps` is in `src/cli/schema.rs` and is dispatched in
`src/main_parts/dispatch.rs` with the other shared, ungated commands.

## Phase model

The audit mirrors `brokkr check`: each phase returns a `PhaseOutcome`, ran
or skipped with a reason, holding its events. The phase catalogue defines
the report order, wire labels and gating flags. The outcomes determine
`phases_run`, `phase_outcomes` and the finding count.

To add a phase:

1. Add the variant, wire label and gating flag to the phase catalogue.
2. Define its event type in the phase's module and wrap it in a
   `DepsEvent` variant.
3. Return a `PhaseOutcome` from the phase.
4. Implement `Render` for its event and render the section in catalogue order.

A phase backed by an external tool must skip with a reason when the tool is
missing or fails, never error the run, as the ccu phases do.

## Metadata graph

`src/cargo/metadata.rs` loads `cargo metadata` and indexes it into one
`Graph` per load. The graph owns `PackageId` lookups, workspace membership
and reverse Normal-kind adjacency. brokkr deserializes the subset deps
needs with no extra crate dependency. A resolving query requires a graph
with valid package and node references, and a node for every listed
package. An empty edge lookup for a listed package therefore means that it
has no such edge. The `--no-deps` query has workspace
facts and a null resolve field. Both queries validate the paths that
brokkr uses and distinguish a missing package source from Cargo's null
for local packages. Live resolved edges require both kind and target
fields. Cargo uses null for the Normal kind and for an unconditional edge.

The snapshot parses package sources once and shares them with host
projections. Git and path audits and focus read the same `PackageSource`.
The unknown case retains the raw source string, as does the Git focus label.
Dependency rules read declared dependency kinds separately. An omitted
declared kind maps to Unknown. Fixture lint uses the shared package
classification for path checks and the wire source string for lock
identities and origin diagnostics.

Focus enumerates simple reverse Normal paths with per-path ancestry so
converging routes stay visible. Each route stops at its first member. The
walk retains one active path and visits completed routes as it finds them.
Focus sorts one matched package's routes by labels and then by package IDs.
Each sequence of IDs is distinct. Exhaustive output can still grow
exponentially.

Duplicate detection computes Normal reachability once before grouping
packages by name and version. It starts the workspace-anchor walk at each
nonmember picker before merging labels. Each walk visits each
nonmember once because its output is a set of anchors.

Deps loads one resolving snapshot. The shared projection walks reachable
nodes from the workspace members and evaluates each distinct selector once.
It follows edges with a retained kind and builds one graph index from the
result. The projection records undecided selectors so the report can
identify retained uncertain edges. Cargo resolves features before emitting
its own target-filtered graph, so the in-process view can differ from a
separate Cargo query.

Cargo can emit inactive kinds for a package pair that has another active
kind. The audit filters each kind independently. An active Dev declaration
keeps the package in the projection, while an inactive Normal declaration
for the same pair contributes no Normal reachability.

`src/cargo/rustc.rs` caches successful version probes. The cache key samples
the working directory, toolchain pin, and every regular `PATH` candidate for
the compiler and wrappers. The metadata key uses the same candidate scan
for Cargo. It also samples ancestor manifests and, for locked queries,
ancestor lockfiles. The key includes the paths and text of the selected
Cargo config files and their includes. If brokkr cannot read the config
chain, it runs Cargo without caching the query.

These stat checks leave program selection to the child spawn. Interpreter,
mount and toolchain changes can escape the stamp. Use fresh queries where
an operation changes inputs the key misses during one invocation.

`workspace_dep` reads manifests with the `toml_edit`-based `ManifestDeps`
walker in `src/manifest.rs`, the same one the `[manifest]` convention checks
use, because `cargo metadata` doesn't surface workspace inheritance.

## Cargo stand-ins

`--metadata` and `--package-list` are modes beside the audit, not phases: they
have no findings and no summary. `DepsRequest` selects the mode.

`--metadata` prints the `raw_json` the shared loader keeps, after the loader
has validated it. A typed projection would drop fields and make every existing
consumer translate. The mode is read-only to dispatch: no project state, run
log or standard hold, and a conditional hold for the tree policy, as for
`install --names`.

`--package-list` runs `cargo package --list` once per member, because the
stable output puts no header between packages and the JSON format is unstable.
It runs under the command hold, since cargo resolves for it.

The listing has to see the project's own files. The tree policy's edits rename
the pin and leave a sidecar in `.cargo`. A manifest's `include` and `exclude`,
and Git's ignore rules, match on names, so mapping the edited names back can't
recover a file cargo left out. The mode's order is:

1. Dispatch applies no tree edit and creates no project state or run log.
2. With `disable_toolchain`, the handler hides the pin, asks `rustup show
   active-toolchain`, and puts the pin back. It asks for the identity rather
   than the path of `cargo`, since a toolchain without a cargo borrows
   another's. It skips this step when `RUSTUP_TOOLCHAIN` is already set, and
   asks nothing when no pin moved or `cargo` isn't rustup's proxy.
3. It activates the empty tree policy. That recovers any edit still standing,
   fails if it can't, and keeps the checkout reserved for the listing. The
   drop in step 2 only warns about a failed restore.
4. Cargo runs with that toolchain in `RUSTUP_TOOLCHAIN`, which outranks the
   pin.

Each call names `NAME@VERSION`, so cargo refuses a package whose version was
edited after the metadata query. A change that only adds build metadata still
matches. The listing isn't a snapshot: an edit while cargo runs can show in it.

## ccu shell-out

`src/deps/ccu.rs` runs `ccu --json` pinned at `schema_version=1`, killed
past `CCU_DEADLINE`. The `stale` thresholds are the `STALE_DAYS` and
`ABANDONED_DAYS` constants there; they are policy, not project config. One
response feeds both phases. The `checks` array is required. An absent
executable emits `ToolMissing`, while a failed invocation or invalid
response emits `ToolFailed` with the cause. A decoded response can carry
`CcuIncomplete` events alongside usable results. An unusable wall clock
skips only `stale`. deps delegates network checks to ccu.

brokkr deduplicates identical upgrade observations by all outdated event
fields, including manifest path and line. The stale phase counts each crate
and latest version once.

An outdated event uses ccu's `target` for the version associated with
`severity`. Its `latest` field keeps the registry version, which also
supplies the release date lookup for `stale`.

The `OutdatedComplete` marker and the flat `rev`, `branch` and `tag` fields
on a git-dependency event stay for NDJSON consumers that read them.
Example streams in `src/deps/fixtures/` record these compatibility fields
and show how focus represents two routes with identical compact labels.

## Publish-cycle walk

The graph uses the metadata path of each local declaration to identify its
workspace target. For different path spellings, the walk compares cached
canonical directory paths. A failed lookup leaves the edge unresolved. After
the walk, an unresolved edge is an error only when no cycle was found and
its target leads back to its source, counting other unresolved edges as
real. Otherwise the verdict is the same either way.

The walk collects the dependency key's declarations across equivalent target
selectors, after resolving inheritance, and keeps those with a path and the
edge's package name. Metadata lists one entry per declaration, and Cargo
strips only the versionless ones, so one version among them keeps the edge.
Cargo encodes both an omitted requirement and an explicit
wildcard as `req = "*"`. For an ambiguous dev edge, the phase reads the
member's manifest and follows workspace inheritance before checking for a
version. If the member declaration or its inherited workspace declaration is
missing, brokkr reports a metadata contract error: assuming either answer
would invent the edge's verdict.

An unknown declared dependency kind on a local edge between publishable
members produces a metadata contract error. The kind controls whether the
edge survives publication. The shared metadata decoder still preserves
unknown kinds for consumers that can use them without that decision.

The walk reports one cycle per back edge and prunes on a visited set, so a
back edge into an already-finished member is never examined and the list
can be partial. That is a deliberate trade. Exhaustive enumeration means
dropping the pruning, with an exponential worst case, or implementing
Johnson's algorithm. The limitation costs nothing when the output is a
gate, since any cycle fails; for scoping, the caveat line and re-running
after each fix make the loop sound.

`brokkr check`'s `publish_cycle` phase calls the same function and renderer,
so the two commands can't disagree about a tree. Keep it one function.

`scripts/publish-cycle-fixture.py` creates a new throwaway workspace in either
shape for manual end-to-end checks. Choose an unused output path for each
shape. Run the audit from outside an active brokkr command. The lock protocol
refuses a child command that requires the lock its ancestor holds.
