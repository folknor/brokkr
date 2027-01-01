# brokkr#334 - Sharing sweep lists

Use `packages = ["*"]` today. Add two ways to fill a list in either
`[[check]]` or `[[lint_sweep]]`. Derive it from the workspace when the
project wants new members or features to join automatically. Give an exact
list a name when joining it requires a decision. Keep every other sweep
setting local. Add a separate warning for members no test sweep selects.

The distinction matters on the next edit. Splitting a private test helper
in straumr should take **zero sweep edits**. Enabling another backend in
pbfhogg's single-backend checks should still take a deliberate edit.

## What straumr would write

Replace these five entries in place. All other entries, includes, profiles
and rules stay where they are. This is proposed syntax except for the glob.

```toml
[[check]]
name = "all"
resolve = "workspace"
packages = ["*"]
features = { inventory = "declared" }
parallel = { budget = 32 }
rustflags = ["-Ctarget-cpu=native"]
env = { STRAUMR_NATIVE_BUILD = "1" }

[[check]]
name = "doctests"
resolve = "workspace"
doc_only = true
packages = ["*"]
features = { inventory = "declared" }
rustflags = ["-Ctarget-cpu=native"]
env = { STRAUMR_NATIVE_BUILD = "1" }

[[lint_sweep]]
name = "alone"
resolve = "alone"
packages = { members = "publishable" }
features = { inventory = "declared", format = "bare" }

[[lint_sweep]]
name = "windows-all"
resolve = "workspace"
target = "x86_64-pc-windows-msvc"
when = "off"
packages = ["*"]
features = { inventory = "declared" }

[[lint_sweep]]
name = "macos-all"
resolve = "workspace"
target = "aarch64-apple-darwin"
when = "off"
env = { CARGO_UNSTABLE_BUILD_STD = "std,panic_abort,test" }
packages = ["*"]
features = { inventory = "declared" }
```

I compared the arrays with the member manifests. The four full entries
have identical lists, 30 packages including devtools and test helpers,
and 73 qualified features including `straumr-pki/test-support` and
`straumr-tls/webpki-roots`. That is 412 strings. The only omitted
`[features]` key is `default`, and defaults are enabled. There is no
blacklist in these four. The always-on `alone` lint instead takes the 13
publishable members and the union of 35 bare names. Preserve that spelling
because projection uses it. Compare membership as sets during migration,
and inspect order separately since the current `alone` list puts host
before dial.

Keep the smaller proofs explicit. For example, `http1-server` resolves
just the server as a group with defaults off, asks for five features and
checks `without`. Adding every feature except its own h2 could enable h2
through another edge. Keep its test selectors and required tests too.
The `minimal` lint checks absence of several default features. The wasm
lint selects just five crates. None is a variant of the full inventory.

## What brokkr already knows

- A package operand can be a glob, name or package ID spec. `"*"` matches
  every member by name, including a root package. `"straumr-*"` would miss
  the first differently named member. Empty or absent `packages` compiles
  Cargo's default members. Those happen to be all members in straumr's
  virtual workspace. The sweep guide also calls for explicit selection
  with virtual-root features. The glob states the intent even if defaults
  change. Keep empty distinct, including the complete profile's requirement
  for a workspace-shaped doctest carrier.
- `resolve = "workspace"` lets every member contribute features even if
  only some compile. Group and alone require explicit selection. The
  former resolves the selected set together, the latter one at a time.
  `test_exclude_packages` tests the workspace minus matches, leaves clippy
  selection alone and conflicts with explicit packages. `build_packages`
  prebuilds helpers. Neither substitutes for test selection.
- Neither sweep accepts `all_features`. The internal flag, CLI switches
  and implicit all-features check when there are no check entries do not
  supply such a key. Keep rejecting `features = "all"`. The sentinel was
  removed because a new feature silently changed existing proofs.
  Derivation explicitly opts into following a particular inventory.
  `--all-features` also includes implicit features, cannot subtract requests
  and can turn on `default` itself.

## List rules

1. Keep literal arrays as they are. Add `packages = { members = "publishable" }`
   for workspace members whose Cargo metadata `publish` is anything except
   an empty array. This includes unrestricted and registry-limited crates.
   Expand to names in deterministic order. Fail planning on an empty
   result so it cannot select the defaults by accident.
2. `features = { inventory = "declared" }` reads the actual member
   manifests' literal `[features]` keys except `default`. Take the explicit
   package selection after operand expansion, or all workspace members for
   an unscoped workspace resolution. That lets a default-member build ask
   for features across its resolution domain without changing which
   packages compile. Ignore test-only exclusions and extra prebuilds in
   choosing owners. Generate sorted unique `package/feature` strings.
   No features yields no requests. Defaults stay under
   `no_default_features`. Never walk feature values as extra requests.
3. Optional `except` removes exact generated tokens. For `resolve = "alone"`
   only, `format = "bare"` takes the sorted union of names first, so
   `except = ["test-support"]` removes that request across owners.
   Reject blank, repeated or unmatched exceptions on these new forms.
   Subtraction controls requests only. Defaults, dependencies or another
   requested feature can still enable one. Use `without` for resolved
   absence and `requires` for presence, with the appropriate kinds.
4. Exact shared lists live under the existing strict `[test]` namespace.
   A new top-level table could steal a legacy hostname. For example,
   bifrost can move its two arrays here and use the same two references
   in each of its three HTTP-free lints.

```toml
[test.package_lists]
sockets = ["bifrost-net-core", "bifrost-smtp", "bifrost-imap", "bifrost-sync"]

[test.feature_lists]
http-free = [
    "bifrost-net-core/metrics", "bifrost-smtp/account-error",
    "bifrost-smtp/dkim", "bifrost-smtp/test-support", "bifrost-smtp/tokio",
    "bifrost-smtp/tracing", "bifrost-sync/metrics",
]

[[lint_sweep]]
name = "http-free-windows"
when = "off"
resolve = "alone"
packages = { list = "sockets" }
features = { list = "http-free" }
no_default_features = true
target = "x86_64-pc-windows-msvc"
```

Definitions are nonempty literal arrays of the corresponding existing
type. A reference fills one whole field. Preserve order and spelling.
Allow forward references after normal include composition, with ordinary
array replacement per name. Reject unknown names, wrong kinds, mixed
forms and unknown fields at load, naming the sweep and key. No nesting,
string interpolation or special array tokens. Keep rule `from` lists
independent for now. A rule can intentionally inspect fewer roots.

Bifrost illustrates why metadata alone cannot reproduce a policy based on
manifest keys. SMTP's optional dependencies expose implicit `tracing` and
`serde`. The three lists request tracing and omit serde as well as
`bifrost-imap/dav`. Deriving from Cargo's feature map minus dav would
add serde. Deriving from literal declarations would lose tracing. Preserve
the lists pending review. Keep the three dependency rules resolving the
off lints on their respective targets. Its `install-shape` can use
publishable membership (all 15 today), while its doctests deliberately
name three. Its edit profile script also checks sweep order, a different
question from member selection.

## Fit across the other configs

I followed the top-level includes in the 15 requested projects. In
particular, the following four projects put sweeps in
`brokkr.d/checks.toml`.

- pbfhogg shares ten packages between `all` and `all-serial`. A different
  nine recur in `musl` and seven gate lints. They drop source-policy,
  and even the ten omit guard-portability. Name both arrays independently.
  Reuse the three-token hotpath and allocation variants across package
  and target choices. Keep the two single-backend requests distinct.
- elivagar can replace six names with `["*"]`. Cargo defaults to lib and
  CLI only. Keep the two-package mlt group and its forwarding claims.
- nidhogg's single server io-uring request stays literal. fylgja excludes
  voice from its nextest baseline and selects it again in a curated lane.
- In their root configs, shepr can use `["*"]` for 31 members, keeping
  both prebuilds. Its root package alone is the default. hodd and natle
  can derive five and eight qualified requests respectively without
  changing empty package selection. Keep hodd's two-feature Windows lint
  and five shipped packages separate. Retire natle's sweep-features array
  comparison only with that migration.
- piners can keep five explicit packages and derive its ten bare names
  with `{ inventory = "declared", format = "bare", except = ["test-support"] }`.
  Its dev-dependencies can still supply test-support. Check its harness
  config assertions before switching.
- Leave short lists inline. dellingr pairs corpus and ordinary lanes with
  different filters. gpui separates platform flags and test exclusions.
  protohoggr tests swap, aa and both. broadarrow separates telemetry
  conversion from schema-only. sluggrs requests both `wgpu` and
  `wgpu/vulkan`, the latter a dependency request no member inventory
  can infer. None needs a list definition.

## Where expansion belongs

Split parsed sweep declarations from concrete entries. Decode after
composition in `config_parts/check.rs`, expand static references before
existing validations, and retain typed inventory requests. Keep config
loading independent of Cargo. Validate explicit selection structurally
and keep today's duplicate checks for literal entries. Compare derived
values once known, including against literal twins, respecting profile
and dependency-rule distinctions.

At planning, reuse `WorkspaceMembers` and the metadata behind
`WorkspaceFeatures` for the actual build root. Read each selected manifest
once per inventory for declared keys. Cargo's feature map also contains
implicit names. Cache only within a consistent workspace snapshot and
refresh after manifest edits by scripts. Report missing metadata or
unreadable manifests with the source path and sweep. Never fall back to
empty arrays. Resolve off entries when demanded by name or rule.

Materialize ordinary lists before narrowing or projecting. Pass the same
result to profiles, dependency rules, claims, test and lint replay,
audit, graph, doctest matching and the configured builds census in
`front/configured.rs` used for retention. Keep source names for diagnostics
only. A reference must produce the same build identity as its expansion.
In particular do not implement alone by blindly prefixing every token.
A qualified token may also route through another member's dependency.
Show expanded requests and their source in audit.

## Finding missing members

Add a warning to `check --audit` with its existing success status. Compare
workspace members with the union of normal test package selections in
the planned profile, including inherited sweeps and composed lanes.
Label the profile. Use the ordinary unscoped plan for this finding so
`-p` or a one-off filter cannot create gaps. With no profiles use the
normal baseline including the implicit fallback. Use the existing
selector for defaults, globs, IDs and test exclusions. Count neither
lint nor doc-only entries, dependencies, prebuilds or member checks.
Report a member reached only by curated or filtered lanes as such.
An incomplete inventory warrants an incomplete finding.

Allow `[test] untested_members = [{ package = "helper", reason = "fixture only" }]`
as an explicit acknowledgement. Warn on stale names or members now fully
selected. An exclusion in one sweep alone says nothing about other lanes.
Keep this separate from quarantine and complete coverage. Selection
cannot prove a test executed. A package may have no targets or all its
tests filtered out. Actual execution evidence needs lane results.
The warning also cannot detect a missing cross-target lint or feature.

## Rollout and decisions

First snapshot literal plans and compare with expanded equivalents,
including defaults versus star, implicit optional features, aliases,
stale exceptions, includes, off lints, narrowed runs and equal doctest
builds. Test adding a private member and a published feature, then
removing each. Check the warning with a lint-only member and fylgja's
voice lane. Keep old load results, argv, ordering and retention unchanged
for every config without new syntax.

Migrate straumr separately. Its `scripts/check_workspace.py --write-lanes`
already rewrites the four full pairs of arrays. Replace `project_lanes`
and those array comparisons with assertions about the chosen selectors,
defaults and lane policy. Adapt the separate `alone` comparison and retain
the guard on other full selections. Keep the unrelated manifest, CI,
dependency and environment checks. The same command generates the 37
off lints in `brokkr.d/libraries.toml` via `check_library_features.py`.
Keep that generator and its refusal checks. One sweep per feature owner
group, including expected failures, is a different problem.

I would reject sweep inheritance. The shared part crosses check and lint
boundaries, while target, environment, filters and harness must stay
visible. I would also skip set algebra and a general matrix generator.
Two named arrays cover the recurring subsets. Keeping only generated
TOML still leaves four copies to review, and names alone still leave a
manifest inventory to maintain.

Three choices remain for the owner.

1. Is automatic adoption of new declared features acceptable for full
   sweeps? I recommend yes by explicit opt-in. If review of each addition
   matters more, use a named literal list and keep the inventory check.
2. Should a second inventory include Cargo's implicit features? I would
   defer it until bifrost settles whether SMTP serde belongs. Keep
   declared semantics stable either way.
3. Should missing members warn during ordinary checks too? Start with
   audit only. If projects want a stronger signal, offer an opt-in gate
   warning after seeing the noise from intentional subsets.
