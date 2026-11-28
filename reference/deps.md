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
with valid package and node references. The `--no-deps` query has workspace
facts and no resolve graph. Both queries validate the paths that brokkr
uses before indexing the snapshot.

The snapshot parses package sources once and shares them with host
projections. Git and path audits and focus read the same `PackageSource`.
The unknown case retains the raw source string, as does the Git focus label.
Dependency rules read declared dependency kinds separately. Fixture lint
uses the wire source string to compare lock identities and report origins.

Focus enumerates simple reverse Normal paths with per-path ancestry so
converging routes stay visible. Each route stops at its first member. The
walk retains one active path and visits completed routes as it finds them.
Focus sorts one matched package's routes by labels and then by package IDs.
Each sequence of IDs is distinct. Exhaustive output can still grow
exponentially.

Duplicate detection computes Normal reachability once before grouping
packages by name and version. Its workspace-anchor walk visits each
nonmember once because its output is a set of anchors.

Host-filtered views are projected from the same resolving snapshot using
its target selectors. A cfg selector the host evaluator can't decide is
kept, so filtering errs toward showing an edge. `src/cargo/rustc.rs` owns the
cached host, release and commit parse from the rustc selected in the project
directory.

`workspace_dep` reads manifests with the `toml_edit`-based `ManifestDeps`
walker in `src/manifest.rs`, the same one the `[manifest]` convention checks
use, because `cargo metadata` doesn't surface workspace inheritance.

## ccu shell-out

`src/deps/ccu.rs` runs `ccu --json` pinned at `schema_version=1`, killed
past `CCU_DEADLINE`. The `stale` thresholds are the `STALE_DAYS` and
`ABANDONED_DAYS` constants there; they are policy, not project config. One
response feeds both phases. The `checks` array is required. An absent
executable emits `ToolMissing`, while a failed invocation or invalid
response emits `ToolFailed` with the cause. A decoded response can carry
`CcuIncomplete` events alongside usable results. An unusable wall clock
skips only `stale`. deps delegates network checks to ccu.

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
canonical directory paths. Cargo encodes both an omitted requirement and an explicit
wildcard as `req = "*"`. For an ambiguous dev edge, the phase reads the
member's manifest and follows workspace inheritance before checking for a
version.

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

`scripts/publish-cycle-fixture.py` writes a throwaway workspace in either
shape for manual end-to-end checks. Run the audit from outside an active
brokkr command. A script check holds the global lock, and the lock protocol
refuses a child command that requires the same lock.
