# brokkr deps

`brokkr deps` audits `Cargo.lock`, through `cargo metadata`, for dependency
smells. It works in any Rust and git repo, with or without a `brokkr.toml`.
Two of its modes stand in for raw cargo commands: `--metadata` for `cargo
metadata --no-deps`, and `--package-list` for `cargo package --list`. This
page covers what the command is for, its usage, its output and data source,
focus mode, those two modes, and then the reference for each check.

The command bundles the checks you would otherwise run by hand (`cargo tree
-d`, `cargo audit`, `cargo outdated`, reading the lockfile) into one report.
It is written for someone touching `Cargo.toml` who wants to know whether
they just made things worse. It doesn't replace `cargo audit` or `cargo
deny`, which have richer rule languages and CI integrations: `brokkr deps`
is the daily triage view.

## Usage

These are the forms the command takes:

```sh
brokkr deps                     # all checks, terse text output
brokkr deps PKG                 # focus mode: metadata and chains for PKG
brokkr deps hashbrown@0.17.1    # focus mode pinned to one version
brokkr deps mime                # substring fallback if no exact match
brokkr deps --json              # NDJSON
brokkr deps --no-fail           # exit 0 even when findings exist
brokkr deps --metadata          # the document `cargo metadata --no-deps` prints
brokkr deps --package-list      # files `cargo package` would ship
brokkr deps --package-list PKG  # the same for one member
```

A completed audit exits `1` if it has any findings and `0` otherwise.
Findings include duplicate versions, git and path dependencies,
publish cycles and unused workspace dependencies. Native-code and ccu
events are informational. With `--no-fail`, findings also exit `0`.
Errors such as invalid configuration, failed metadata loading or failed
output still fail the command.

## Output

The audit runs like `brokkr check`: each smell is a phase that emits zero or
more events.

- **Text**: the default, `[deps]`-prefixed lines grouped by phase. Every
  finding prints, with no cap and no flag to set one.
- **JSON**: `--json` emits NDJSON on stdout, one type-tagged event per line.
  Operator messages, including lock waits and errors, go to stderr.

A successful full audit ends with a `summary` event; focus mode emits chain
records instead. The summary has these fields:

- `phases_run`: the phases that completed
- `findings`: the count from the phases that drive failure
- `phase_outcomes`: every phase as `ran` or `skipped`, with a `reason` on a
  skipped phase, for example
  `{"phase":"stale","status":"skipped","reason":"..."}`
- `projection`: the target triple, or null if unavailable, in `target`.
  The `undecided_selectors` array lists the distinct selectors brokkr retained
  because it could not evaluate them.

A shared-tool failure reports every phase that relies on `ccu` as skipped
(see outdated).

## Data source

The full audit loads unfiltered metadata and projects a graph for the host
of Cargo's configured compiler in the project directory. brokkr queries
that compiler for configuration facts fixed by the target triple. It
retains edges whose selectors are undecided and reports their count in
text output. If the compiler probe cannot supply a triple or its facts,
selectors that need those facts stay undecided.

Focus mode searches the projected graph first and uses the original
snapshot for fallbacks. A projection filters existing resolve edges.
Cargo can resolve a different set of features in a target-specific query.
Network checks shell out to `ccu`.

brokkr runs `cargo metadata` with `--locked`, which is what makes the
command audit `Cargo.lock`. Without it, cargo re-resolves whenever the
lockfile is missing or behind a manifest, rewriting `Cargo.lock` and
querying the registry index, so the report would describe a graph that
exists only in that run. With it, a missing or out-of-date lockfile is an
error: bring it current with a build first, since `deps` never generates
one.

brokkr doesn't pass `--offline`. Metadata reads every dependency's own
manifest, so cargo still downloads a crate whose source isn't in the local
cache yet. Cargo doesn't consult the index once the lock is complete.

## Focus mode

Focus mode answers "who is pulling in this crate?" with the upward chain.
Give a crate name, optionally pinned to a version:

```sh
brokkr deps foo
brokkr deps hashbrown@0.17.1
brokkr deps mime              # substring fallback: mime, mime_guess, ...
```

Focus mode suppresses the other phases. For each matched package it emits a
one-line metadata header, then every distinct Normal-kind chain down to it
from the nearest workspace member on that route. A workspace member
matches its own single-package chain. A focus spec requires a package name
and, if it contains `@`, a version suffix. The number of chains can grow
exponentially when routes repeatedly split and converge.

The report shows the package header followed by its chains.

```text
[deps] hashbrown 0.17.1  source=crates.io
         manifest=/opt/cargo/registry/.../Cargo.toml  (6 chains)
[deps]   bifrost-graph 0.1.0 -> reqwest 0.13.3 -> h2 0.4.14
           -> indexmap 2.14.0 -> hashbrown 0.17.1
[deps]   ...
```

The `source` field shows `crates.io`, `workspace`, `path` or `registry=URL`
for an alternate registry. Git labels keep Cargo's source string, including
the requested ref and resolved commit when present. Unrecognised sources
also keep Cargo's spelling.

Text shows the resolved `manifest` path. Paths within the project appear
relative to the invocation directory where possible. Other paths appear
absolute.

Two chains can have identical names and versions even when Cargo resolves
them through different packages. When their labels match, text includes
Cargo's package IDs at the hops where the routes differ.

Each JSON record has the same `source`, Cargo's `package_id` and the absolute
`manifest_path`. The `chains` array holds the compact name and version
labels in workspace-to-target order. Read the corresponding chain and hop
in `chain_package_ids` to distinguish routes with identical labels. An
optional `prefix_note` explains an all-target or substring fallback.
Records from the projected graph include the `projection` object described
in Output.

Resolution falls back in three steps:

1. **Exact match in host-filtered metadata**, the common case.
2. **Exact match in unfiltered metadata**, when the spec resolves only for
   an inactive target. brokkr prints `SPEC: not in host-filtered graph;
   showing all-target chains`, so you know the chains come from another
   target.
3. **Substring search across all package names**, case-insensitive, when
   neither exact lookup matches. brokkr prints every match after a `no
   exact match for "SPEC"; showing N substring matches` note, so `brokkr
   deps mime` lists `mime`, `mime_guess` and the rest without your knowing
   the exact name. A valid spec with no matches returns an error.

The false-positive risk is low: blame is deterministic, and the substring
fallback runs only when exact lookup fails.

## Workspace metadata

`brokkr deps --metadata` prints what `cargo metadata --no-deps
--format-version 1` prints: one JSON document describing the workspace, its
members, and their targets, features and declared dependencies. Point a script
that reads cargo's output at it unchanged:

```sh
brokkr deps --metadata | jq -r '.packages[].name'
```

- **Cargo's own document.** brokkr checks that it can read the document and
  prints it as cargo wrote it, fields brokkr doesn't use included. The output
  is JSON with or without `--json`. Cargo's warnings aren't shown.
- **Nothing is resolved.** The query needs no lockfile, fetches no crates and
  doesn't write `Cargo.lock`. `resolve` is null, and `packages` holds the workspace
  members alone. For a dependency's version and source, use focus mode.
- **It rarely waits.** It takes the global lock only in a configured tree
  where `disable_toolchain` or `strip_rustflags` is active, or where an
  interrupted edit needs recovery. Otherwise it answers while another
  command holds the lock.
- **Worktrees.** In a checkout brokkr made for `--commit`,
  `target_directory` and `build_directory` name the directories brokkr
  builds that checkout in.

`--metadata` takes no `PKG` and no `--no-fail`.

## Package file list

`brokkr deps --package-list` lists the files `cargo package` would put in a
member's archive, so you can see what a release ships before you publish it.
It writes no archive and builds nothing.

```text
[deps] mylib 0.3.0: 5 files
[deps]   .cargo_vcs_info.json
[deps]   Cargo.lock
[deps]   Cargo.toml
[deps]   Cargo.toml.orig
[deps]   src/lib.rs
```

Without `PKG` it lists the packages `cargo package` would select: the
workspace's default members, or the package in the current directory. If cargo
is too old to report the default members, brokkr asks you to name a package.
`PKG` is a Cargo package spec (`foo`, `foo@1.2`) or a glob over member names
(`foo-*`). It matches workspace members only and has no substring fallback.
An unmatched `PKG` is an error that names the members.

`--json` emits one `package_list` record per package, with `name`, `version`,
`package_id`, `manifest_path` and the `files` array.

- **Paths are archive paths.** Cargo generates some files, such as
  `Cargo.toml` and `.cargo_vcs_info.json`, and copies a readme or license
  from outside the package to its root. Don't join a path onto the package
  directory and expect a file.
- **The working tree is listed.** Uncommitted and untracked files count, as
  with `cargo package --allow-dirty`. A plain `cargo package` refuses such a
  tree.
- **The lockfile isn't changed.** An existing `Cargo.lock` that is out of
  date is an error, as in the audit. A missing one is not: cargo generates
  the archive's copy.
- **All or nothing.** If cargo can't list one of the packages, the command
  fails without printing any list. Cargo's warnings, such as a missing
  description, print as brokkr warnings with the package's name.
- **The project's own files.** `disable_toolchain` and `strip_rustflags`
  don't change the listing (see `brokkr man config disable_toolchain`).
- **A line feed in a file name** splits the name in two, because cargo's
  stable output is one path per line.

The command takes the global lock, since cargo resolves the workspace for it.
`--no-fail` doesn't apply.

## Checks

Each check below is one phase of the full audit. The ones that count as
findings drive the exit code; the informational ones don't.

### duplicate_version

`duplicate_version` reports a crate resolved at two or more versions, and
assigns blame. When foo 1.0 and foo 2.0 both ship, you want to know who
picked each and what in your `Cargo.toml` you can change to fix it. Each
version pin has two fields:

- **`picked_by`**: the pin's direct parents, one reverse step through the
  resolve graph. In JSON each picker has `name`, `direct` and an optional
  `version`; a workspace member has `direct: true` and no version. The text
  renderer keeps the compact `NAME (direct)` and `NAME VERSION` labels. This
  answers "who landed on this version?" without JSON consumers parsing
  labels.
- **`via_workspace`**: the workspace-direct dependencies that lead to the
  pin through at least one dependency between them and the pin. brokkr
  checks each route by package ID before merging names. A name can appear
  in both fields when it identifies a picker and a dependency above a
  picker on another route. This answers "what
  in my `Cargo.toml` can I update?" without your running `cargo tree -i`.

The phase filters packages and pickers before counting versions.

- **Host target.** brokkr projects the resolving snapshot to the host in
  process. Edges confined to inactive targets are dropped. A target
  expression brokkr can't evaluate stays in the graph.
- **Normal kind.** Each package and picker must be reachable from a
  workspace member through Normal edges alone.
- **Version.** Packages with the same name and version contribute a single
  pin, with pickers and workspace routes merged across sources.

The text renderer prints each crate's versions and pickers:

```text
[deps] 2 crates with multiple versions:
[deps]   hashbrown: 2 versions
[deps]     0.14.5  picked by dashmap 6.2.1
[deps]     0.17.1  picked by indexmap 2.14.0  [via calcard, reqwest]
[deps]   foo: 2 versions
[deps]     1.0.3  picked by old-lib 0.4
[deps]     2.1.0  picked by new-lib 2.0, our-crate (direct)
```

For the upward chain to one crate, use focus mode.

### git_dependency

`git_dependency` reports any package with `source = "git+..."`. The event
has the repo URL, the requested ref (branch, tag, rev, or the default
branch) and the resolved commit SHA from the source fragment. JSON keeps the
request in `requested_ref` and the lockfile pin in `resolved_rev`: a
manifest's `?rev=X#Y` is reported as `requested_ref:
{"kind":"rev","value":"X"}` and `resolved_rev: "Y"`. The event also keeps
flat `rev`, `branch` and `tag` fields for NDJSON consumers. `rev` holds the
resolved fragment, falling back to a requested `?rev=` when Cargo provides
no fragment.

An empty ref selector or fragment supplies no ref value.

### path_dependency

`path_dependency` reports any package with no source that isn't a workspace
member, with its resolved manifest path. It follows the path display rules
in Focus mode. JSON keeps the absolute `manifest_path`. A path dependency
outside the workspace can come from an unpublished fork or a hand-patched
dependency that wouldn't reproduce on a clean checkout.

### publish_cycle

`publish_cycle` reports a dependency cycle among publishable workspace
members. `cargo build` resolves the whole workspace at once and accepts one.
`cargo publish` uploads one crate at a time and needs every dependency in
the published manifest to exist on the registry already, so a cycle has no
valid publication order. The failure appears at release time, long after the
change that introduced it merged, which is why it is worth a phase.

The phase identifies member edges by their declared local dependency paths,
including paths that resolve to the same directory through a symlink. A
same-name dependency from a different source does not establish a workspace
edge. The phase uses unfiltered metadata so a target-specific dependency can
close a cycle. For a dev-dependency with a wildcard requirement, brokkr reads
the manifest, including the workspace declaration when inherited. An
explicit `version = "*"` counts as a version. If the member declaration or
its inherited workspace declaration is missing, brokkr reports a metadata
contract error. brokkr checks the dependency key in every matching target
table, including equivalent cfg spellings. If one of those local
declarations names a version, the edge counts, because Cargo publishes that
declaration.

A path can stop resolving after Cargo reported it. brokkr then can't tell
whether the dependency is the workspace member. If the edge could complete a
cycle and no other cycle was found, brokkr reports an error with both paths.
An edge that could not complete a cycle doesn't affect the result.

An unrecognized Cargo dependency kind on a local edge between publishable
members prevents the phase from determining whether that edge is published.
brokkr reports a metadata error for that edge.

Two exclusions follow from how publication works:

- **Version-less dev-dependencies don't count.** Cargo strips a dev-dep
  with no version requirement (the `{ path = "..." }`-only form) from the
  published manifest, so workspace test helpers may point back at their own
  dependents. Such an edge exists locally and vanishes on publish.
- **`publish = false` members are excluded.** They are never uploaded, so no
  edge through them can block a release.

A dev-dep that also names a version is published and does close the cycle.
Deleting its `version` key usually fixes the cycle without restructuring
anything, so the renderer names that edge, with a caveat: the fix is a fact
about `cargo publish`. A project that releases through its own planner may
order the graph by local `path =` edges whatever their kind
(nautilus_trader's `scripts/ci/publish-cargo-crates.sh` does, on purpose).
Such a planner still sees a path-only dev-dep, so the hint carries the
qualifier rather than promise a fix that leaves some gates red. Detection is
unaffected; only the advice depends on the consumer.

The phase emits a publish cycle event with two fields, and counts as a
finding:

- **`members`**: the loop, rotated to start at its lexicographically
  smallest member, so one cycle found from different roots dedups to one
  event.
- **`edges`**: one per member, closing back to `members[0]`, each tagged
  `normal`, `build` or `dev`.

The phase prints nothing when there is no cycle, like every other section,
rather than an all-clear line.

The list may be partial, and says so. The walk reports one cycle per back
edge and prunes on a visited set, so it never examines a back edge into an
already-finished member, and several loops through one member surface one
at a time. Every report with a cycle ends with a caveat line telling you to
re-run after each fix.

The limitation doesn't affect gating, since any cycle fails the run. It
matters when you use the output for scoping: choosing between "delete this
one edge" and "restructure the crate" depends on whether removing the named
edge leaves anything else entangled. Re-run after each fix until the report
is empty: that loop is sound even though one report isn't complete.

`brokkr check` runs the same check as its `publish_cycle` convention phase,
with the same renderer, so the two commands can't disagree about a tree.
Use `deps` to investigate a cycle; `check` stops one from merging. See
`brokkr man check publish_cycle`.

### workspace_dep

`workspace_dep` reports a `[workspace.dependencies]` entry in the root
manifest that no member inherits with `dep = { workspace = true }`. Such an
entry is dead weight, and counts as a finding.

`cargo metadata` doesn't surface workspace inheritance, so this phase reads
the manifests directly: the root for the declarations, and each member,
through its metadata `manifest_path`, for its `workspace = true` uses.
Metadata still supplies the workspace root and membership. The phase parses
manifests as the `[manifest]` checks do, preserving Cargo dependency-table
paths, package and target kinds, target cfgs, aliases and inherited package
names. It ignores similarly named dependency tables under metadata, which
Cargo doesn't interpret as dependency declarations.

The `[deps] workspace_dep_ignore` list exempts names that are legitimately
unreferenced, such as dev tools or top-level members. An entry ending in `*`
is a prefix match (`cargo-*`). Every ignore entry must match a declared
workspace dependency during a full audit. Focus mode skips this check with
the rest of the phase.

A root or member manifest that can't be read or parsed fails the run rather
than being skipped. A skipped root would read as an all-clear, and a skipped
member would lose its inherited dependencies and report them as unused.

### native_code

`native_code` lists dependencies that pull non-Rust code into the build. The
`-sys` suffix can't identify native code reliably: `js-sys` and
`windows-sys` are pure-Rust FFI declarations, while some native bundlers
have no suffix. The event's `reason` records which signals apply:

- **links a native library**: the manifest's `links` key is set, the marker
  Cargo reserves for linking a system or bundled native library and what
  makes a real `-sys` crate. It is in the event's `links` field.
- **compiles non-Rust code**: the crate has a build-dependency on a known
  native-toolchain crate: `cc` (C and C++), `cmake`, `cxx-build` (C++) or
  `nasm-rs` (assembly). It is in the `toolchains` field. `cxx-build` pulls
  in `cc`, but a cxx user lists `cxx-build` as its own direct build-dep, so
  scanning direct build edges suffices.

brokkr computes `reason` from `links` and `toolchains` and keeps it in the
JSON event for consumers.

The phase uses the same projected metadata as `duplicate_version`. Edges
with undecided selectors can contribute native-code events. The phase
skips workspace members.

The phase is informational, like `outdated` and `stale`. Native code is a
portability, cross-compile and supply-chain heads-up, not a defect, so it
doesn't drive the exit code:

```text
[deps] 1 dependency with native code:
[deps]   libsqlite3-sys 0.38.1  compiles (cc) + links sqlite3
```

A build script that runs a compiler directly, not through `cc`, `cmake` or
the others, is invisible unless it also sets `links`.

### outdated

`outdated` shells out to `ccu --json`, the check-updates tool, pinned at
`schema_version=1`. If `ccu` is missing, install it and put it on `PATH`.
The phase emits one outdated event per direct dependency that isn't up to
date at each distinct source file and line. Each event names the dependency,
installed version, source file and line number. The
upgrade arrow points to the version ccu selected, and the severity describes
that upgrade as `patch`, `minor` or `major`. JSON includes that version in
`target` and the newest registry release in `latest`.

The events are informational and don't count as findings. brokkr prints
`ccu reported no upgrades.` when there are no upgrade candidates or reported
gaps. A partial response keeps its usable results and emits
`ccu_incomplete` events with a phase and reason. These include unanswered
lookups, missing installed versions, missing upgrade targets and
unrecognized upgrade severities.
If the latest version is known for an unclassified upgrade, the reason
includes it. Upgrade classification gaps leave usable release dates
available for `stale`.

The summary reports whether each phase ran or was skipped. The
`outdated_complete` marker ends the events from a decoded response for
NDJSON consumers. Check for `ccu_incomplete` events to identify gaps.

brokkr kills `ccu` past a wall-clock deadline. A missing executable emits
`tool_missing`. A launch failure, timeout, unsuccessful exit or invalid
response emits `tool_failed` with the cause. Both events have a primary
`phase` and a `phases` array with every phase skipped by the failure.
A clock before the Unix epoch skips `stale` alone. These skips leave the
audit's exit status to the gating phases.

### stale

`stale` uses the same `ccu --json` response as `outdated`. It emits a stale
event when a dependency's `latest_released_at` reaches a built-in age
threshold, with severity `"abandoned"` at a higher built-in threshold.
You can't configure the thresholds. The closed severity values are
serialized as strings.

The phase looks at the latest version's age, not the installed version's,
to answer "is this project maintained?". A long gap since the latest release
hints that nobody is pushing fixes upstream, whichever version you are on.

It is informational, like `outdated`. Age counts UTC calendar days. brokkr
applies the offset in a timestamp such as `2024-11-12T18:34:21.123456+00:00`
and reads a date alone as a UTC day. A missing or invalid release date, or
one on a later UTC day than the run, emits a `ccu_incomplete` event for
`stale`.
