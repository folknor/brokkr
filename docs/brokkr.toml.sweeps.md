# Sweeps and test profiles

This page covers the brokkr.toml tables that decide what `brokkr check` and
`brokkr test` build and run. The check section covers `[[check]]` sweeps, the
lint_sweep section covers shapes that are linted and never tested, and the
parallel section covers the concurrent test lane. The doctests section covers
the doctest obligation, the test section covers `[test]` and its profiles,
and the quarantine section covers the coverage ledger. The rest of the schema
is in `brokkr man config`; how the lanes run is in `brokkr man test-lanes`.

## check

The optional `[[check]]` array declares sweeps. Each entry is one clippy and
test sweep with the entry's feature flags, and profiles in `[test.profiles]`
reference entries by name. A shape you want linted but can't or needn't test
is a `[[lint_sweep]]` instead (see lint_sweep below).

These entries declare a full sweep, a consumer sweep, and a sweep in a
virtual workspace:

```toml
[[check]]
name = "all"
resolve = "workspace"
features = ["test-hooks", "linux-direct-io", "linux-io-uring", "commands"]
build_packages = ["pbfhogg-cli"]

[[check]]
name = "consumer"
resolve = "workspace"
no_default_features = true
features = ["commands"]
build_packages = ["pbfhogg-cli"]

# These two must work together without another member's features.
# `env` pins a build-affecting var for the whole sweep.
[[check]]
name = "core"
resolve = "group"
packages = ["nautilus-core", "nautilus-common"]
features = ["high-precision"]
env = { HIGH_PRECISION = "1" }
```

Two entries that differ in nothing but the name are a load error, since the
second would prove nothing new. They may be equal if different profiles run
them, or if a `[[dependency_rule]]` names one of them.

The legacy `[check]` table form, with `consumer_features`, is rejected at
parse time with a migration message. Move the flags into a `[[check]]` entry.

The keys with short definitions are listed here; the longer ones have their
own sections below:

- **`name`** (required): the label shown in output and the key profiles use
  to reference the entry. It must be unique.
- **`resolve`** (required): which packages' features are resolved together.
  See resolve below.
- **`requires`, `without`** (default `[]`): features that must be on, or off,
  in what the sweep builds. See requires below.
- **`features`** (default `[]`): an explicit list of cargo features. The
  `features = "all"` sentinel is rejected. Enumerate features so that adding
  one to `Cargo.toml` doesn't silently broaden the sweep. See features below
  for package-qualified tokens and narrowed runs.
- **`no_default_features`** (default `false`): emits
  `--no-default-features`.
- **`build_packages`** (default `[]`): cargo packages rebuilt with the
  entry's feature flags, projected onto each package, before the test phase.
  You need it when `tests/cli_*.rs` integration tests invoke a separate CLI
  workspace member. Without it, `cargo test -p LIB` leaves that binary as it
  was last built, and the consumer-sweep contract goes unverified.
- **`packages`** (default `[]`): the packages the sweep compiles, in clippy
  and the tests. Whether other members lend them features is up to `resolve`.
  Without it the sweep compiles cargo's default members. A virtual
  workspace (one with no root package) needs it to use `features`, since
  cargo rejects `--features` at the workspace root. `build_packages` only
  pre-builds CLI binaries; `packages` scopes the check itself.
- **`test_exclude_packages`** (default `[]`): packages omitted from the test
  phase only, which then tests every other member. Their features still count
  under `resolve = "workspace"`. Clippy keeps Cargo's default package selection
  (see `brokkr man clippy`). Use it for a member whose test binary can't link
  here, for example one needing a system library the host lacks. It is mutually
  exclusive with `packages`, since you can't both `-p`-select and
  `--workspace`-exclude; setting both is a parse error.
- **`env`** (default `{}`): environment variables exported to every cargo
  subprocess the sweep runs: clippy, the test-phase pre-build and the test
  run. Use it to pin a build-affecting toggle, such as a codegen flag whose
  drift you'd otherwise see only in `git status`, so `brokkr check` is
  reproducible without exporting it by hand. It merges under a referencing
  profile's `env`, and the entry wins on a key collision. `{root}` in a
  value, here or in a profile's `env`, becomes the build root (the working
  directory, where cargo runs), so a value can name a file in the tree
  without hard-coding one checkout's path. Build scripts run in their own
  package's directory, so a relative path can't do this.
- **`tests`, `skip`, `only`** (default `[]`): per-entry libtest filters.
  `tests` becomes cargo `--test NAME` target selectors, `skip` becomes
  libtest `--skip SUBSTR`, and `only` becomes libtest positional substring
  filters. They are ANDed with a referencing profile's filters of the same
  name: they append and never replace. You can express a curated subset, such
  as one named test per package, as several sibling entries under one
  profile instead of one sweep running a whole package set's tests.
- **`lib_tests`** (default `false`): selects the library unit-test harness,
  cargo `--lib`. Cargo unions it with the `tests` selectors as it unions
  target flags, so `lib_tests = true` with `tests = ["error_boundary"]` runs
  the lib's unit tests plus that one integration test. Cargo's
  explicit-selection rule applies: every selected package's library is
  selected, `test = false` or not. It is also a profile key, where an
  explicit value replaces an inherited one (`false` clears it). It isn't
  spelled `tests = ["lib"]`, which names an integration test called `lib`.
- **`required_tests`** (default `[]`): see required_tests below.
- **`profile_required`** (default `false`): see profile below.

### Package operands

An entry of `packages`, `build_packages` or `test_exclude_packages` is whatever
cargo takes after `-p` or `--exclude`:

- a package name: `foo`
- a package ID spec: `foo@1.2.3`, `foo@1.2`, or a URL such as
  `path+file:///ws/foo#1.2.3`
- a glob over the names of the workspace's members: `foo-*`

When brokkr plans a sweep, it replaces each entry with the members it selects.
So it doesn't matter how two sweeps spell a package, and a new member that a
glob matches joins the sweep by itself.

An entry in `packages` that selects nothing fails the build. In
`test_exclude_packages` it excludes nothing, and the check can pass. Run
`brokkr check --audit` to find each exclusion that matches no workspace member.

### features

A `features` entry may be package-qualified (`piners-vm/opcode-counts`). The
features belong to what resolves together. Under `resolve = "workspace"` and
`"group"` every build of the sweep has all of them, also when `-p` or
`brokkr test` compiles only a part.

A package that resolves by itself gets only its own share of the list:

- each package of a `resolve = "alone"` sweep
- a `build_packages` package that isn't in a group's `packages`

Such a build drops, and announces, exactly the tokens that only other packages
route. Every other token is kept and reaches cargo as written:

- unrecognized tokens, which nothing in the entry's selection routes
- malformed tokens (`dep:x`, `a/b/c`)
- `dep/feature` requests whose dependency a selected package declares, even
  when that dependency lacks the feature

Cargo rejects the last kind with its own message, as the full run would. The
routing rule is in `brokkr man check feature-projection`.

### rustflags

The `rustflags` key (default `[]`) is a token list of extra `rustc` flags,
such as `["--cfg", "madsim"]`. brokkr exports them as `RUSTFLAGS` on the
sweep's cargo processes only, appended to any inherited `RUSTFLAGS`. When the
environment already has the encoded form, brokkr composes with
`CARGO_ENCODED_RUSTFLAGS` instead.

A global cfg like `--cfg madsim` changes every crate in the build. brokkr
keeps those builds beside the plain ones, so sweeps with different flags don't
rebuild each other's work. Sweeps with identical flags share their builds, so
several madsim legs compile the simulator once.

Setting `RUSTFLAGS` or `CARGO_TARGET_DIR` in `env` is a parse error, so each
has one unambiguous source. An argument holding a space,
such as `--check-cfg=cfg(mode, values("a"))`, is kept whole: brokkr moves the
value to `CARGO_ENCODED_RUSTFLAGS` and decodes the inherited `RUSTFLAGS` into
it.

Cargo never hands `RUSTFLAGS` to rustdoc, so brokkr also places the `--cfg`
and `--check-cfg` entries, and only those, in rustdocflags wherever the
sweep's rustdoc runs:

- the rustdoc phase
- the sweep's doctests (inline, `doc_only`, or a derived carrier), so they are
  collected and compiled under the cfg their library was built with

brokkr puts them where cargo reads them without displacing the project's own
rustdocflags. It appends them to `CARGO_ENCODED_RUSTDOCFLAGS` or
`RUSTDOCFLAGS` when either is set, the sweep's `env` included. Otherwise it
passes `--config` at the live `target."cfg(all())".rustdocflags` or
`build.rustdocflags` layer. A unit that cargo gives no rustflags gets none of
these either, such as a proc-macro crate under a `target` sweep.

Cargo 1.96 and later read cfg-table `rustdocflags`. On earlier versions,
rustdoc receives none of the flags brokkr adds at
`target."cfg(all())".rustdocflags`.

When a `target.*.rustdocflags` table in the cargo config has a selector brokkr
can't evaluate, the flags go in `build.rustdocflags` on a guess, and the run
warns once per sweep. That includes a selector naming the sweep's own cfg,
such as `cfg(sweep_mode)` beside `rustflags = ["--cfg", "sweep_mode"]`: brokkr
judges selectors without the sweep's rustflags. If that table applies,
rustdoc runs without the cfg. Setting `RUSTDOCFLAGS` in the sweep's `env`
makes the placement exact. It outranks every config source, so it must also
carry any target or build `rustdocflags` the project needs.

The cfgs brokkr forwards are those it reads in the `rustflags` list, walked
after any `RUSTFLAGS` the environment already sets, as rustc reads the joined
value. brokkr does not expand an `@file` response file. When the list holds
one, a token with the 0x1f separator, or a `--cfg` with no operand, the run
warns once per sweep that the forwarded set may differ from what rustc reads.

### resolve

The required `resolve` key says which packages' features are resolved
together, and so what the sweep proves:

| `resolve` | Features come from | Proves |
| --- | --- | --- |
| `"workspace"` | every workspace member | the workspace works together |
| `"group"` | exactly the entry's `packages`, together | they work together without another member's help |
| `"alone"` | each of the entry's `packages` by itself | each works without its siblings |

Cargo turns on a feature of a shared dependency when any package it resolves
asks for it. A crate can therefore compile only because a sibling enabled
something. `"workspace"` hides that, `"group"` shows it for the group as a
whole, and `"alone"` shows it for each package.

There is no default. A `[[check]]` or `[[lint_sweep]]` without the key doesn't
load, and the error names every such entry. `"group"` and `"alone"` need
`packages`.

`-p` never changes what resolves together. It picks which part of the sweep
is compiled, so `brokkr check -p PKG` and `brokkr test -p PKG` build `PKG` with
the features it has in the whole sweep. To ask what a few packages prove by
themselves, use `brokkr check --group` or `--alone`
(`brokkr man check package-scope`).

brokkr ignores a `resolver.feature-unification` setting in your Cargo config.

How an `"alone"` sweep runs its packages is in
`brokkr man test-lanes resolving-alone`.

### requires

The `requires` and `without` keys (default `[]`) name features that must be
on, or off, in what the sweep builds, whoever turned them on. `features` is
what the sweep asks for, and these are what must come of it:

```toml
[[check]]
name = "minimal"
resolve = "alone"
packages = ["report"]
no_default_features = true
requires = ["serde/derive"]
without = ["serde/rc", { feature = "syn/full", kinds = ["build"] }]
```

An entry is `"PACKAGE/FEATURE"`, for a workspace member or any other crate. It
is about the production build: what the libraries and programs link. The table
form names other parts with `kinds`:

- **`normal`**: the production build, as without the table
- **`build`**: build dependencies, and what they depend on
- **`dev`**: dev-dependencies, and what they depend on

`requires` holds if every build of the package in that part has the feature. A
package that isn't there fails it. `without` holds if no build of the package
has the feature, so a package that isn't there satisfies it. An `"alone"` sweep
is judged over all its packages.

The `dependency_rules` phase judges both before anything is built, in every
`[[check]]` and `[[lint_sweep]]` that has them, whichever sweeps or `-p` the run
selects. A lint sweep with `when = "off"` is left out. A claim that doesn't hold
fails the check and names the package versions at fault.

The same phase resolves every one of those sweeps, with or without a claim. So
a feature that cargo refuses, such as a misspelled one, fails the check before
anything is built, also in a sweep this run doesn't reach.

### harness

The `harness` key (default `"libtest"`) picks the engine that executes the
sweep's test phase:

- **`"libtest"`**: brokkr's own lanes (serial, `test_threads`, `parallel`,
  `isolation = "process"`).
- **`"nextest"`**: the linked nextest engine, as a fast process-per-test
  executor.

brokkr synthesizes the nextest config per run: zero retries, no
default-filter, no test groups, and brokkr's own 20s per-test watchdog as
`slow-timeout` plus `terminate-after`. brokkr never opens the checkout's
`.config/nextest.toml` and never reads `NEXTEST_PROFILE`, so everything the
sweep runs and claims comes from `brokkr.toml`.

brokkr owns the compile shape: selection, features, `resolve`, profile and
`[lints]` allows. It translates the sweep's `skip` and `only` into the
engine's own filters, and maps the profile's `test_threads` onto the
engine's in-flight count. Unset or zero uses the operating system's available
logical parallelism, or one if that count is unavailable. The explicit
cgroup quota cap applies when brokkr calculates host-relative libtest
budgets. The `harness` value controls execution, so nextest and libtest
sweeps with equal compile inputs share their builds and dedupe in clippy.
Use nextest for a sweep that needs concurrent process isolation.

A nextest sweep is legal under a `certifies = "complete"` profile. The
`prepare` phase takes a nextest lane's selection from the engine's own
listing, the one the lane then executes, keyed per binary like every other
lane. A package-scoped `[[quarantine]]` entry spans every binary of its
package.

These combinations are load errors:

- `harness = "nextest"` with `parallel`
- `harness = "nextest"` with `resolve = "alone"`, since the lane runs one build
  per sweep
- `harness = "nextest"` on a profile setting `isolation = "process"`, which
  is redundant since the engine already isolates
- `fail_fast` without `harness = "nextest"`

More is in `brokkr man test-lanes nextest`.

### fail_fast

The `fail_fast` key (default `true`, nextest entries only) decides whether
the lane stops at its first failed test. Stopping kills the tests in flight,
so their destructors don't run and whatever they made on disk stays, and the
tests not yet started get no verdict.

With `fail_fast = false` the lane runs every selected test and reports every
failure. A failed sweep still ends the test phase, so later sweeps don't run:

```toml
[[check]]
name = "default"
resolve = "workspace"
harness = "nextest"
fail_fast = false
```

A test that exceeds the 20s cap ends the lane either way. Without fail-fast
the tests in flight at that point finish, each under its own cap, and the lane
stops starting new ones. Tests the engine had already queued may still run.
An interrupt or a phase ceiling kills the tests in flight in both modes.

### doc_only

The `doc_only` key (default `false`) makes the entry run doctests and nothing
else, as `cargo test --doc` selects them. It runs serially, with the entry's
selection, features, `resolve` and cargo profile. Doctests live in cargo's
`--doc` pseudo-target, which no binary fan-out can run. So outside a complete
claim, a doc-only entry is how you run the doctests of a `parallel` or nextest
build.

A doc-only entry runs doctests regardless of `[test] doctests`, since the key
is the entry's own opt-in. It uses cargo's meaning of `--doc`, which also
tests a library whose manifest sets `doctest = false`. Under a complete claim
it discharges the doctest obligation of the tested build it equals. The claim
derives a carrier for every other tested build, so the entry is never
required there (see doctests below).

`--doc` is exclusive, so a doc-only entry owns cargo target selection
outright. brokkr refuses these on it:

- entry `tests`, `lib_tests`, `exclude_tests` and `required_tests`
- forwarded target selectors
- entry-level `skip` and `only`, since doctests can't be enumerated and a
  filter on them could never be audited for liveness
- under a complete claim, profile-inherited filters too; compose the doc
  twin as its own filterless lane

Doc-only sweeps sit outside the coverage pair audit, which reports them on
the coverage line. They are execution policy, never build shape.

### exclude_tests

The `exclude_tests` key (default `[]`) lists integration-test targets, by
name or by glob using `*` and `?`, that the sweep doesn't run. It is unioned
with any profile `exclude_tests`, and it is never cargo argv. Cargo has no
complement selector, and writing the complement out as explicit `--test`
flags would change what cargo builds and refuses: a bin whose required
features are off, or a `--lib` no package can scope.

The targets are built with the rest and dropped from what the lane executes.
These lanes honour the key:

- `parallel`
- `harness = "nextest"`, as a filterset term
- a profile's `isolation = "process"`

A serial lane refuses it when its sweeps resolve. An entry matching no
integration-test target the lane built is an error, the stale-name failure
cargo gives `tests`. Excluded targets' tests are non-run pairs for the
coverage audit, so `curated` accepts the key. Under a complete claim the
universe enumeration still lists every built harness, an excluded one
included: exclusion stops its tests running, not its listing. brokkr refuses
`lib_tests` and `exclude_tests` with `doc_only`.

### required_tests

The `required_tests` key (default `[]`) names tests the entry has to run and
pass. A filter can't promise that. It matches by substring in every binary
the sweep selects, so when the test you wrote it for is deleted or renamed,
any other test whose path holds the text keeps it alive:

```toml
[[check]]
name = "faults"
resolve = "workspace"
features = ["fault-injection"]
lib_tests = true
tests = ["integration"]
only = ["fault_injection::", "error_boundary_fault_sweep"]
curated = true
required_tests = [
    { binary = "dellingr", test = "vm::fault_injection::tests::fires_only_once" },
    { binary = "dellingr::integration", test = "failures::error_boundary_fault_sweep" },
]
```

`test` is the whole path, as `cargo test -- --list` prints it. `binary` is
spelled the way brokkr's reports spell one:

| `binary` | The tests of |
| --- | --- |
| `PACKAGE` | the package's library, whatever `[lib] name` says |
| `PACKAGE::TARGET` | the integration test `TARGET` |
| `PACKAGE::bin/TARGET` | the bin `TARGET`; `example/` and `bench/` work the same |

Both are compared whole, with no globs. The key selects nothing, so the
sweep's own keys still have to select the test. It needs no filter beside it
and doesn't depend on `curated`. It isn't part of the build shape.

A required test that is missing, filtered out or `#[ignore]`d fails
`brokkr check` under every profile, in the `coverage` phase. A sweep that
runs ignored tests (`include_ignored`) can require one. The rules for lanes,
builds and narrowed runs are in `brokkr man test-lanes required-tests`.

The key can't show that a test still needs its feature. If someone removes
the `#[cfg(feature = "...")]` from a required test, it still runs in this
sweep, so the check stays green.

These are load errors:

- a `binary` in no form above, or a `test` that is empty or holds whitespace
- the same test listed twice
- the key on a `doc_only` entry, which has no test binaries

### profile

The `profile` key (unset by default) is the cargo profile the sweep compiles
and runs under: `"dev"` (alias `"debug"`) or `"release"`. Unset means the
command's own default: dev under `brokkr check`, and the CLI or
`[test] debug` answer under `brokkr test`. Custom `[profile.*]` names aren't
accepted. brokkr derives `BROKKR_TEST_BIN_DIR` from the profile's `target/`
subdirectory, and cargo's mapping from a custom profile to its directory
isn't reliably readable.

This key is the only way to split profiles per sweep. `[test] debug` is one
project-wide default and applies to `brokkr test` alone. A profile lane can't
set a cargo profile either, because a lane selects which tests run, never how
they are built. A repo with a wall-clock contract that only holds optimized
declares one release entry with the timing tests, and the rest of the suite
keeps the fast dev build:

```toml
[[check]]
name = "timing"
resolve = "workspace"
profile = "release"
only = ["tape_lateness_under_acceleration", "read_market_latency"]
curated = true

[test.profiles.timing]
sweeps = ["timing"]
```

The profile reaches every cargo run that compiles the sweep: clippy, the
test-phase pre-build, the test run and the coverage enumeration. The
process-isolated lane executes the binaries that pre-build produced.
`BROKKR_TEST_BIN_DIR` points at the matching `target/` subdirectory, so a
test that spawns its just-rebuilt binary finds the one this sweep built.

Unlike `curated` and `test_exclude_packages`, the profile is part of the
build shape. `cfg(debug_assertions)` decides which code exists, so a dev and
a release sweep of the same features are two compiles and two lint surfaces,
and neither dedupes into the other. Plan for two consequences:

- Clippy runs once per profile, not once for both.
- Under a `certifies = "complete"` profile, the release sweep enumerates its
  own coverage universe, so a narrow one wants `curated = true`, as a narrow
  `rustflags` sweep does.

`brokkr test` honours the key too, one sweep at a time. An explicit `--debug`
or `--release` wins, then the sweep's `profile`, then `[test] debug`. That
order keeps the split honest. A project can set `[test] debug = true` for the
fast inner loop, and the documented
`brokkr test tape_lateness_under_acceleration` still won't switch to dev and
fail on the build profile instead of on the code.

The `profile_required` key (default `false`) says the sweep can only run
under its `profile`, which it then requires; brokkr refuses the entry without
one. Use it for a sweep whose features only compile with `debug_assertions`
(a `compile_error!` under `not(debug_assertions)`), or whose tests assert
what only one profile does.

`profile_required` changes `brokkr test` alone, the one command with a
profile flag. A `--debug` or `--release` asking for the other profile leaves
the sweep out of the run before anything is built, instead of overriding the
pin into a guaranteed `BUILD FAILED`. brokkr names it on the plan line
(`requires dev: SWEEP`) or, for a lone sweep, on a `SKIP` line. With no flag,
or the agreeing one, nothing changes. The key isn't part of the build shape,
since it decides which runs include the sweep and never what is compiled.
`[[lint_sweep]]` doesn't accept it, since nothing overrides a lint sweep's
profile. This entry pins a dev-only fault-injection sweep:

```toml
[[check]]
name = "fault-injection"
resolve = "workspace"
features = ["fault-injection"]
profile = "dev"
profile_required = true
```

### target

The `target` key (unset by default) is the target triple the sweep compiles
and runs for, as a bare name such as `"x86_64-unknown-linux-musl"`. Custom
`.json` specs are refused, and unset builds for the host. Use it for code
gated on `cfg(target_env)` and friends, which no host sweep compiles:

```toml
[[check]]
name = "musl"
resolve = "workspace"
target = "x86_64-unknown-linux-musl"
build_packages = ["pbfhogg-cli"]
parallel = {}
```

Like `profile`, the triple reaches every cargo run of the sweep as
`--target`: clippy, rustdoc, the pre-builds, the test run, nextest and the
coverage enumeration. It is build shape, so a host and a musl sweep of the
same features never dedupe in clippy and keep separate coverage universes.
`BROKKR_TEST_BIN_DIR` points at `TARGET_DIR/TRIPLE/PROFILE`.

A triple may open with `{host_arch}` in place of its architecture, naming
the host's own member of a target family:

```toml
[[check]]
name = "musl"
resolve = "workspace"
target = "{host_arch}-unknown-linux-musl"
```

`{host_arch}` is the architecture component of the host triple, from the
`host:` line of `rustc -vV`. brokkr asks the compiler chain Cargo runs under
the sweep's env: Cargo's wrappers and Cargo config `[env]` included, as
Cargo asks it. On an x86_64 host
the sweep above is `x86_64-unknown-linux-musl`, and on an aarch64 host it is
`aarch64-unknown-linux-musl`. The component is the triple's first one as
spelled, so an armv7 host yields `armv7-unknown-linux-musl`, which is no
target; spell such a family literally.

Config load checks the spelling only. Each run resolves `{host_arch}` before
anything runs, and from then on the sweep is the concrete triple: the build
shape, the cargo argv, `check --audit` and every phase see it, so it dedupes
with a literal entry naming the same triple. A compiler that can't report its
host fails the run, naming the sweep. `{host_arch}` works the same in a
`[[lint_sweep]]`.

`target = "host-tuple"`, Cargo's own placeholder, resolves the same way to
the host Cargo itself was built for, from the `host:` line of `cargo -vV`
under the sweep's env, which is what Cargo expands it to.

### Target execution

brokkr executes a target sweep's test binaries itself in every lane, so the
host must be able to run them. x86_64 musl runs natively on an x86_64 glibc
host, so the whole suite runs, parallel lane included.

brokkr learns whether this machine can execute the binaries by executing
them, never in advance. A binary it can't execute fails when it is first run,
with the OS error (`Exec format error`) and the file. No pre-build check
refuses a triple, because nothing built ahead of the lane's own binaries
proves what the kernel does with them. A binfmt_misc handler, or the ELF
loader, accepts or rejects individual files of one triple. And the triple's
facts alone would refuse an emulated host that runs such a sweep today.

Before anything builds, a run does report a difference. For each tested
target lane it attempts, brokkr prints one line when the triple's
`target_os`, `target_arch`, `target_pointer_width` or `target_endian` differ
from the compiler host's. The line names the sweep, the triple and the
compiler host:

```text
sweep 'musl': target aarch64-unknown-linux-musl differs from compiler host
x86_64-unknown-linux-gnu; ...
```

The line states a difference, not a verdict. brokkr prints none when the
facts agree or can't be read, and `brokkr test` prints it too.

brokkr refuses, rather than bypasses, a runner that may apply to the
triple:

- `[target.TRIPLE].runner`
- its `CARGO_TARGET_TRIPLE_RUNNER` spelling
- a `[target.'cfg(...)']` runner brokkr can't prove false for the triple

So emulation through a cargo runner, such as qemu as `runner`, isn't
supported. Emulation the kernel applies itself (binfmt_misc) is invisible to
brokkr and runs like native execution. A host runner keeps its usual
treatment.

### Target preflight

Before anything builds, each test lane resolves the triple against the
compiler cargo would use under the sweep's env: `RUSTC`, `CARGO_BUILD_RUSTC`,
`build.rustc`, then `rustc`. The cfg facts come through Cargo's wrappers and
Cargo config `[env]`; the library directory comes from that compiler
directly, since Cargo never asks a wrapper for it, so a wrapper that switches
toolchains can make the install check describe another toolchain. The test
lanes' preflight refuses:

- a triple the toolchain has no standard library for
  (`rustup target add TRIPLE`)
- a cargo older than 1.89, which builds a cross target's doctests without
  running them
- forwarded `--target`, `--config`, `--manifest-path` or `--target-dir`

Clippy refuses none of these. The `rustdoc` phase only reads the triple's
cfg facts from the same compiler, to place rustdocflags. So neither refuses
a missing standard library or an older cargo; rustc reports a missing
library itself wherever a crate needs one.

The sweep's `env` may not set `CARGO_BUILD_TARGET`, and brokkr overrides an
ambient one. There is no check for a C compiler. Which one a `cc`-based build
script picks is its own decision, and its error names it (`musl-gcc` from
`musl-tools` on Debian and Ubuntu).

Cargo's own rules apply under `--target`. `RUSTFLAGS` and the `rustflags`
tables reach the target's units only, not build scripts or proc-macros. So
the same goes for a sweep's `rustflags`, the `[lints] allow` flags, and the
cfg entries placed in rustdocflags.

brokkr matches `[target.'cfg(...)']` tables against the triple's facts from
the chain's `--print=cfg --target` answer, asked in the stdin shape Cargo
sends. A wrapper that switches compilers only on Cargo's full target-info
query answers that shape from another compiler. The report must include a target architecture.
brokkr uses the names the triple alone fixes:
`target_arch`, `target_os`, `target_family`, `target_env`, `target_vendor`,
`target_abi`, `target_pointer_width`, `target_endian`, `unix` and `windows`.
Any other name leaves the selector undecided. An undecided selector refuses a
runner, and the allows fall back to `build.rustflags`.

### curated

The `curated` key (default `false`) declares the entry a hand-picked subset
for coverage. The entry must have its own `tests`, `lib_tests`,
`exclude_tests`, `skip` or `only` filters; an unfiltered curated entry would
be an uncounted full sweep, so it is a parse error.

Both effects apply only under `certifies = "complete"` profiles:

- The entry is exempt from the complete-universe rule. A complete profile
  need not reference it, so a curated subset can live in its own
  deliberately-run profile while a gate exists.
- When a gate lane does run it, the coverage audit exempts its build shape's
  non-run pairs from the universe. They are counted and reported in the
  trailer, like `test_exclude_packages`, and in the `--json`
  `coverage.curated` field. They are never orphaned and never credited to a
  `[[quarantine]]` entry.

The exemption is keyed on the sweeps, not the shape, so a non-curated entry
sharing a build shape with a curated one keeps that shape fully audited.
`curated` is coverage policy only and never part of the build shape, so a
curated and a plain sweep of the same shape still dedupe to one clippy run.

This config declares a deterministic-simulation (madsim) gate as sibling
sweeps. They share the builds their flags have in common, each runs its own
subset, and a `sim` profile selects them together:

```toml
[[check]]
name = "sim-common"
resolve = "workspace"
packages = ["nautilus-common"]
features = ["simulation"]
rustflags = ["--cfg", "madsim"]

[[check]]
name = "sim-core"
resolve = "workspace"
packages = ["nautilus-core"]
features = ["simulation"]
rustflags = ["--cfg", "madsim"]
only = ["virtual_time"]
curated = true

[test.profiles.sim]
sweeps = ["sim-common", "sim-core"]
```

`sim-common` runs its package's full test set, so under a complete gate it
must join the gate's lanes like any other entry. `sim-core` runs only a
`virtual_time` subset and is curated, so its remaining pairs are exempt. The
`sim` profile stays legal beside the gate whether or not the gate's lanes
reference it.

## lint_sweep

The optional `[[lint_sweep]]` array declares build shapes that `brokkr check`
lints with clippy and never tests. With `[rustdoc]`, brokkr also documents
them with rustdoc. A lint sweep is for a shape whose test phase can't run on
this host or isn't wanted. A `[[check]]` entry always runs its tests, and a
cross-target binary the host can't execute fails when it is first run.

This entry lints code behind a `cfg(not(target_arch = "x86_64"))` fallback
from an x86_64 host:

```toml
[[lint_sweep]]
name = "aarch64"
resolve = "workspace"
target = "aarch64-unknown-linux-gnu"
features = ["simd"]
```

A lint sweep takes the build-shape keys of `[[check]]`, with the same meaning
and the same load checks: `name` and `resolve` (both required), `requires`,
`without`, `features`, `no_default_features`, `packages`, `env`, `rustflags`,
`profile` and `target`. It also takes `when` (see when below). These keys
are unknown and a load error:

- every test-shaping key: `tests`, `lib_tests`, `exclude_tests`, `skip`,
  `only`, `required_tests`, `curated`, `parallel`, `harness`, `fail_fast`,
  `doc_only`, `build_packages` and `test_exclude_packages`
- `profile_required`, since no command overrides a lint sweep's profile

The entry is the whole shape. No profile references a lint sweep, and no
profile's `env` reaches it.

`name` must be unique among the lint sweeps and differ from every `[[check]]`
name, since the two share the run's sweep labels and `brokkr clippy --sweep`.
It may not contain `/`, the separator of a lanes profile's `lane/entry`
labels.

### when

The per-entry `when` key decides whether a run includes the lint sweep, by
the run's claim. It uses the vocabulary of `[[script_check]]`,
`[member_check]` and `[[fixture_lint]]`:

| `when` | Runs |
| --- | --- |
| `always` (default) | In every `brokkr check` whose clippy or rustdoc phase runs, under any profile; not in an ad-hoc `--features` run |
| `gate` | Only under a `certifies = "complete"` profile |
| `off` | Never in `brokkr check`; `brokkr clippy --sweep NAME` lints it on demand |

`always` is the default for the reason `[[script_check]]` has it. A lint
sweep is a clippy and rustdoc pass of the kind every check already runs.
`[[fixture_lint]]` compiles a graph the edit loop doesn't, and so starts
gate-only. A `gate` entry is a load error when no
`[test.profiles.*]` declares `certifies = "complete"`, since it could never
run.

The run log names the entries a run's claim left out, and the console
doesn't:

```text
lint-sweep: 1 gate-only sweep not run, no complete claim: aarch64
```

`brokkr clippy --sweep NAME` runs clippy only. Nothing runs a lint sweep's
rustdoc pass on demand.

### run

A run treats lint sweeps this way:

- The lint lanes join clippy and rustdoc after the tested sweeps. They are
  selected, `-p`-narrowed, deduped and reported by the same rules
  (`brokkr man check invocation-selection`). One whose build equals a tested
  sweep's is deduped onto it (`clippy aarch64: deduped`). So a lint sweep
  costs nothing where a running `[[check]]` entry already compiles its
  shape, and under a profile that doesn't select that entry it is real work.
  A `-p` that its `packages` list rules out entirely excludes it, as it
  excludes a `[[check]]` entry.
- The test machinery never sees them: no preparation, test lane, coverage
  universe, doctest carrier or doc-only rule. The tested sweeps' compile
  inputs, test obligations and preparation scheduling are what they would be
  without the lint sweeps. A derived doctest carrier only skips a label a
  lint sweep holds (`foo (doctests 2)`).
- Clippy lints them with `--all-targets` like every gate sweep, so the triple
  must compile the tests, benches and examples too. Rustdoc documents cargo's
  default doc targets.
- No binary for the triple is linked or run, so the triple itself needs only
  its standard library (`rustup target add TRIPLE`). Build scripts and
  proc-macros are host code and still build and run. One that compiles C for
  the target needs that target's C compiler or system libraries, and the
  entry's `env` can point it at them.
- An entry's `env` may also configure a cargo build dir. That serializes the
  clippy and rustdoc runs and leaves preparation alone.
- A missing standard library for the triple fails in clippy and rustdoc with
  rustc's own error (`can't find crate for core`, naming `rustup target add`)
  wherever a crate needs it. There is no separate preflight. The rustdoc
  phase reads the triple's cfg facts (`rustc --print cfg --target`). rustc
  can report them without an installed standard library.
- Lint sweeps are skipped with the phases that run them: a profile's
  `skip_phases` naming `clippy` and `rustdoc`, and the markdown-only
  shortcut. An ad-hoc `--features` or `--no-default-features` run replaces
  sweep selection wholesale and takes none.
- The `--json` trailer's `sweeps` lists each one clippy or rustdoc reached.
  One deduped onto a tested sweep isn't listed separately.

### composition

Lint sweeps compose by the ordinary array rule (`brokkr man config
include`). You replace an included entry by repeating it in full under its
name, and `lint_sweep = []` clears the inherited list.

brokkr claims the key only as an array, so a `[lint_sweep]` table is still a
hostname section. The table and the array can't both stand at that spelling,
so a host of that name moves to `[host.lint_sweep]`. The user-wide config
doesn't accept the key.

## parallel

The `parallel = { budget = N }` key on a `[[check]]` entry runs that sweep's
test binaries concurrently, instead of one after another.

A serial lane, like cargo, runs one test binary at a time, and
`--test-threads` parallelizes only within a binary. So a sweep's wall time
can't fall below the sum, over binaries, of each binary's slowest test, and no
`test_threads` value moves it. That is why a project that has already tuned
threads measures 8 and 16 identically. A single-test binary contributes its
whole duration, because nothing overlaps it. Running the binaries concurrently
collapses that sum to a maximum.

### execution

The fan-out executes the prebuilt binaries directly. brokkr runs one
prebuild, then each test executable under brokkr's reconstruction of cargo's
launch contract:

- the package-root cwd
- the loader path
- `[env]` config
- build-script `rustc-env`
- `CARGO_PKG_*`
- runtime `CARGO_BIN_EXE_*`

The prebuild's generated `OUT_DIR` is a compile-time input. At runtime,
`OUT_DIR` can come from the environment, cargo config or a build-script
`rustc-env` assignment. See `brokkr man check` for direct execution.

What runs is what was built, on every selection shape, `test_exclude_packages`
included. Two consequences follow:

- A configured target runner (`[target.TRIPLE].runner`) or an ambient build
  target refuses the lane instead of being silently bypassed. The sweep's
  own `target` key is honoured.
- Every test lane rejects a forwarded `--no-run`. A parallel sweep also
  rejects `--target`, `--config`, `--manifest-path` and `--target-dir`.

### budget

The budget counts tests in flight, not binaries. Binaries times threads is
the real concurrency: seven binaries at `test_threads = 8` is 56 concurrent
tests, which on an ordinary box is slower than the figure the lane is
chasing. A key naming concurrent binaries would let a config ask for that
while looking like it asked for seven. The number you have already tuned is
the total, so the key takes the total.

The key takes a positive integer, `"cores"` (see cores below), or nothing;
any other value is a load error. `budget = 0` is a load error too. There is
no spelling for unlimited, because an unbounded lane is the mistake the key
exists to make unspellable.

The plan line in the run log names how brokkr reached a host-relative
budget. For an unset budget it prints `cache domain` when brokkr finds L3
and `physical cores; no usable L3 domain` when it counts across the
affinity set. With no usable topology the unset budget prints
`parallelism fallback; no usable topology`, and `budget = "cores"` prints
`cores; no usable topology`. Both then use `available_parallelism()`, or 4
when that fails too. brokkr appends `; quota capped from N` when a cgroup
quota limits the count. An explicit count prints bare.

### allocation

brokkr starts with each binary's share of the serial work multiplied by
the budget. It rounds down to whole slots, with at least one slot and at
most one per test. It then tries to shorten the sweep in two ways.

- Start the longest runs first within each group. All binaries claiming
  several slots fit together and start first. The rest start as slots
  become available. With `parallel.overlap`, brokkr ranks binaries across
  the lanes sharing the budget.
- Try an extra thread for the longest run above the total work divided
  by the budget. Repeat while slots remain and each extra thread cuts
  its binary's estimated time by at least 1%. A binary
  moving from one slot to two needs room for both in the first group.
  No increase gives one binary the whole budget while others wait.

brokkr estimates when the last binary will finish, including time in the
queue. It keeps the original plan if sorting would cost time and only
widens grants when the estimated sweep gets shorter. It models tests in
listing order, each taking the next free thread. A shuffle, a custom
runner or a change in contention can make the estimate wrong.

The cost is the binary's serial cost for this run: the sum of the recorded
durations of the tests it will execute. Those are its selected tests, less
the `#[ignore]`d ones unless the lane runs them, plus the benchmark functions
test mode runs once. brokkr records each test's duration in
`.brokkr/parallel-timings.toml` after every parallel sweep and merges it per
test name. A run doesn't overwrite the record of a test it didn't complete.
Only the retention and size limits under warm-up can remove it. So a plain check that
skips a binary's slow ignored tests leaves their durations in place for the
next gate, and a skip or only filter can't overwrite the costs of tests it
left out. Records are grouped by the `[[check]]` entry name, never the
lane-qualified label, so `default` under plain check and `tier1/default`
under a lanes gate share them. Within an entry a binary is identified by its
cargo resolution, package id and `kind:target`.

Test count is only a fallback. Count-as-cost assumes every test costs the
same, and starves whichever binary is slow but small, which on a
latency-bound suite is the critical path. On the tree the lane was built
for, a binary of ten integration tests out of 2224 computed to one slot. Its
tests then ran end to end for 22.3s of a 24.5s sweep, where overlapping them
would have cost 10.1s.

The cost is serial cost and not wall time, because wall time depends on the
slots the allocator granted, so feeding it back oscillates. Serial cost has
no direct dependence on the grant, though contention between tests under a
wider grant can still move a test's own duration.

There's no cap below the test count. `wall = max(serial / k, slowest)` is
a lower bound on a binary's wall time, not its value, so a cap read off it
can withhold a slot that would have helped. Four tests of 10, 6, 6 and 6
seconds give `serial / slowest` a ceiling of three slots. Three slots take
12s, while four take 10s.

### warm-up

The allocation warms up. The first run of a tree has no history and weights
by count. A test with no record is priced at the mean over the recorded
tests this run executes, across every binary in the plan rather than its
own binary, so one cheap sample can't price its unseen siblings cheap. A
test stays estimated until a run completes it. A failed, aborted or
interrupted run still records the tests that completed. A test it didn't
complete keeps whatever record it had. A binary an interrupt cut off
mid-run reports no tests, so it records nothing.

The timings file never decides which tests are selected or how a result is
judged.
A missing or unreadable file, or one in an older format that no longer
parses, reads as no history. The next run starts a new history when the file
is missing, doesn't parse or is over 64 MiB. If reading it fails for another
reason, such as permissions, brokkr leaves it alone and records nothing.
An allocation is still a performance input, though. A stale estimate can lengthen the test phase, and the phase's time
ceiling judges the longer phase. A test unobserved for 30 days is dropped
on the next write, so renamed and deleted tests don't pile up. If the file
would still pass 16 MiB, the write also drops the tests observed longest
ago. That only
limits what the file keeps: until then, an old record is read like a fresh
one.

> [!NOTE]
> Budget tuning needs settled weights. The first run weights by count, and
> the second is the first to use measurements. Measure a budget change
> across at least two runs after the store has warmed, or a single sample
> can read as a regression when it is only warm-up.

The run log records the smallest and largest grants as `claims N-M`
(see `brokkr man check`). A budget of one runs binaries in sequence.
Larger budgets allow overlap, but the grants alone cannot tell you whether
two binaries ran at the same time.

### Default budget

`parallel = {}` leaves the budget unset. It then resolves to the physical
cores available in one last-level cache domain: a full CCX or CCD on AMD, or
the die on Intel when the process can use that whole domain. Hybrid Intel
parts count P-cores and E-cores alike.

brokkr reads one CPU topology snapshot per invocation that needs it. It
looks at allowed CPUs in ID order and uses the first usable cache reporting
level 3 in sysfs. It intersects the cache's CPUs with the calling thread's
affinity. `brokkr env` prints a detected domain's core count on its
`l3 domain:` line. When the domain is unavailable, the line reads
`not detected` and brokkr counts physical cores across the affinity set
for the default budget.

The default budget groups CPUs by their SMT sibling masks. If a mask is
unusable or the masks disagree, brokkr counts by package and core IDs. Two
cores in a package that reuse an ID then count as one.

brokkr also caps the default budget by the cgroup v2 `cpu.max` quotas in the
calling thread's group and its visible ancestors: quota divided by period,
rounded down, with a minimum of one. Unlimited, unreadable or malformed
quota files add no cap. The `parallel:` line in `brokkr env` shows the
effective default budget after any cap, including when brokkr falls back to
logical parallelism or its fixed default. brokkr can't probe ancestors hidden
by a cgroup mount or namespace. An explicit `budget = N` bypasses the
default and its quota cap.

Both host-relative budgets prefer physical cores. Two tests on the SMT
siblings of one core contend for that core's execution resources. On a
chiplet part, two tests on separate dies pay fabric latency on every shared
cache line. Both look like parallelism without delivering it, so a default
taken from `nproc` would spend wall time in a lane that exists to save it.

### cores

`parallel = { budget = "cores" }` resolves to every physical core the
process may run on, across all cache domains. brokkr takes the online CPUs in
the calling thread's affinity and collapses them onto their SMT sibling
groups (`topology/core_cpus_list`, or `thread_siblings_list` on older
kernels). It then caps the count by the same cgroup v2 `cpu.max` quotas as
the default. With full affinity, readable topology and no binding quota, a
16-core part gets 16 whatever the chiplet layout, and a 12-core part gets
12.

Use it for a suite the one-domain default starves (see Arithmetic
floor below) that must still follow the host it runs on. A fixed `budget = N` in a
shared `brokkr.toml` can't: one number is right for one machine and
oversubscribes or underuses the others.

The count fails closed. If any allowed CPU has no readable sibling list (a
trimmed sysfs), or two CPUs' sibling lists disagree, brokkr doesn't trust the
topology. The budget then falls back to `available_parallelism()`, which
counts logical CPUs, and the plan line says so. Like the default, `"cores"`
is resolved per run and shown in the log only, so whether a config loads
never depends on it.

The lane and its test processes inherit CPU affinity. The default sizes the
lane using one domain. `"cores"` sizes it for the whole allowed set, and
accepts that more tests in flight means more of them pay cross-die latency.
A starved pole outweighs that cost. A latency-bound suite that wants more
than the core count still needs an explicit number.

There is no per-host budget, since host sections take host options only. A
host that needs a different fixed number can include a machine-local file
holding whole `[[check]]` entries (see `brokkr man config include`). The
entries must move out of the including `brokkr.toml`, because a same-named
entry there wins over the included one and makes the local budget inert.
Every checkout must then have that file, or the config fails to load.

### latency-bound

Both host-relative budgets suit a CPU-bound suite. A latency-bound suite,
whose integration tests spawn subprocesses, wait on daemons or sleep, profits
from oversubscription well past the core count, because its threads are
mostly idle. One measured tree ran 3x faster at 24 in flight than at 8, on a
machine with fewer cores than either. If a sweep's tests spend their time
waiting, set `budget` explicitly and measure. The cache-domain default is a
floor for such a suite, not an estimate of it.

### Arithmetic floor

A low budget can still leave a long binary on one thread. For example,
a binary with a 0.94-slot share already fits inside the estimated time
for the whole sweep on one thread. Giving it a second thread would
delay other work.

On a suite of about 150 binaries, budget 6 gave the 193s pole that share.
Both warm runs reported `claims 1-1`. On a many-binary suite, compare
the `claims N-M` line and the slowest binary in the run log with the
lane time in `check-history --details`. If the machine has room, try a
higher budget and compare warm runs.

### tail

A claim is fixed for a binary's whole run. It is the `--test-threads` the
process started with, and libtest offers no way to widen it. When the small
binaries finish, their slots admit queued binaries and nothing else. Once
the queue is empty, the in-flight count decays to the claims of the binaries
still running.

For example, tests of 10s, 9s and 9s take 18s on two threads even
though their total divided by two is 14s. The allocator can anticipate
that tail but may have no spare slot to shorten it. Two options remain:

- **Split the long integration targets at the source.** More `[[test]]`
  targets are more planning units, so a freed slot has queued work to admit.
  Each costs a link, so split the few poles that the `slowest` line and
  `--timings` name, rather than undoing a target consolidation. Keep tests
  that share a provisioned fixture in one target: you choose the boundary,
  which a timing-driven split couldn't know.
- **Use `harness = "nextest"`.** It schedules process-per-test across the
  sweep's binaries under one in-flight count, which is test-granular work
  conservation within the sweep. The price is a process (and its fixture
  setup) per test, and the shared-process detector. It also stops at the
  first failure unless the entry sets `fail_fast = false`.

You can't split a library's unit tests into targets this way. Check
whether a single test accounts for most of the time before raising the
budget.

brokkr doesn't split a binary into several processes itself. The split would
change which tests share a process, so it would need an opt-in key, a
journaled per-process test manifest and per-part validation in accounting.
It still couldn't widen a part once started, and the source split already
gives the gain wherever you can draw the boundary.

### isolation

A parallel lane doesn't isolate. Tests within one binary still share a
process, and that is the point. A shared-process parallel lane is the only
place the process-global-state class of bug is visible at all, such as two
tests contending over a global logger and a shared capture buffer.
`isolation = "process"` dissolves that contention along with the bug's
visibility. The two keys are mutually exclusive, and brokkr refuses a sweep
setting both before any test runs.

What the lane adds is exposure to machine-global state. Several binaries at
once are several processes at once. So a per-machine singleton, such as a
daemon holding an instance lock, a fixed socket path or a shared state dir,
becomes contended where a sequential lane never showed it. That class shows
up as flakes rather than clean failures, which tends to get the lane blamed
for a defect it only exposed. Establish how such state isolates across
concurrent binaries before adopting the lane, and treat the serial side as
the safety valve, not the tuning knob.

### Serial twin

There is deliberately no per-entry serial-group key, because the sweep list
already composes. `[[check]]` entries run one after another by default, so a
second entry with no `parallel` key is the serial lane.

Write the partition with the parallel side enumerated and the complement
unfiltered, never the reverse:

```toml
[[check]]
name = "fanout"
resolve = "workspace"
parallel = { budget = 8 }
tests = ["parser_*", "codec_*"]   # opt in, explicitly

[[check]]
name = "rest"                      # unfiltered: sequential
resolve = "workspace"
```

Both halves then fail safe. A binary added later goes to the unfiltered
complement and shows up serial and slow, not parallel and flaky. A stale
name in the enumerated `tests` list is a hard cargo error (`no test target
named X`, globs included), so the parallel side can't quietly shrink.

The dead-filter guard covers `skip` and `only` only and doesn't judge
`tests`, so cargo's own target resolution is what protects this list. Cargo's
error fires on every run, not only under `certifies = "complete"`, which
makes the coverage gate a third line of defence rather than the first.

Both entries have the same features, so they share a build shape and there
is no second compile. The coverage ledger already reconciles multi-sweep
selections.

### overlap

Set `parallel = { budget = "cores", overlap = true }` on each entry whose
tests can run alongside the others. The default is `false`. The setting
applies to every occurrence of that entry in `brokkr check`, including
repeats and composed profiles. It has no effect on `brokkr test`.

brokkr groups adjacent opted-in lanes with the same slot count on this
host. A different budget starts a new group after the first finishes.
Each group has one queue. brokkr uses the allocation rules above across
all its binaries, so a long run can start early even in the last sweep.
A large claim keeps its place until enough slots are free.

You don't need to order sweeps by duration. brokkr uses each entry's
recorded test times, or counts tests if the group has no history.
Machine load can change the estimates. Compare repeated checks under
similar load before raising the budget. Extra slots can cost more CPU
time for little change in elapsed time.

A doctest lane splits the group. It runs alone where you put it, and a
failure there stops later lanes. For the most overlap, put doctests after
the other lanes. Leave overlap off for tests that depend on an earlier
sweep running first.

Only opt in if two copies of the same test can run together, even under
different features or environments. Each process gets its own environment,
but both can name the same files. Check fixed ports, daemon locks, working
directories, fixtures and scratch paths such as `CARGO_TARGET_TMPDIR`.
Use private scratch per process. Isolate writes to shared databases and
give each process its own namespace in external services. Check that
cleanup routines delete only the files their process owns.

Keep the target directory read-only during tests, including support
executables and shared libraries.

brokkr ends a group at any of these boundaries.

- a skipped entry or an entry without the opt-in
- serial tests, process isolation, doctests and nextest
- bench targets, selected benchmark functions and unlisted binaries
- a missing or changed snapshot, or a lane that needs a build
- extra arguments forwarded to Cargo or libtest, which disable overlap
  for the invocation

A sweep with no eligible neighbor runs as if you left `overlap` off.
It continues to the next binary after a test fails or a binary crashes.

For groups of two or more lanes, the run log lists the entries and shared
budget once. A failure closes the group's queue, even for the failing
sweep. Binaries that already have slots finish. brokkr skips the rest
and all later lanes. A timeout cancels the shared group.
Tests already refused because of a failure keep that reason. Reports stay
in sweep order, whichever binaries started first.

### folding

By default each sweep waits for the preceding sweep to finish.
Sweeps that each resolve one different package alone, with that package's
own features, fold into a single
`resolve = "alone"` entry, whose `features` are the union as bare tokens. Each
package is still a build of its own, and a bare token reaches only a build
whose package defines it (see `brokkr man check feature-projection`). So each
package keeps its old feature set, and the parallel lane queues every build's
binaries under one budget:

```toml
[[check]]
name = "feature-sweeps"
resolve = "alone"
packages = ["app-vm", "app-bench"]
parallel = { budget = 16 }
features = ["opcode-counts", "region-sampling", "hotpath"]
```

The fold changes these things, so treat it as a decision and not a rename:

- brokkr computes the claims and queue order over the merged inventory. The
  timing store and coverage labels (`ENTRY/PACKAGE`) start under the new
  name. A formerly serial entry folded in becomes a parallel one.
- A sweep that resolved the package with `"workspace"` or `"group"` proved
  something else, and folding it changes its features.
- A bare union couples the packages: if one package later adds a feature
  under a name in the list, it is enabled there too.
- Two selected packages emitting a bin of the same name share one path in
  the directory, so keep uplifted names distinct.

## doctests

The doctest obligation decides where a run's doctests execute. Doctests live
in cargo's `--doc` pseudo-target, which has no binary for a `parallel` sweep
to fan out over, and nextest doesn't execute them.

Outside a complete claim, a plain libtest lane runs doctests inline under
`[test] doctests = true` when its target selection includes them. A
`doc_only = true` entry runs them explicitly. When `[test] doctests = true`,
load rejects a config whose `[[check]]` entries are all parallel or nextest
lanes, since an ordinary run would have nowhere to run them.

Under `certifies = "complete"` the obligation is per tested build, whatever
`[test] doctests` says. A doctest under `cfg(feature = "ffi")` compiles only
in a build with that feature, so one workspace doc twin can't stand in for a
package-scoped feature lane.

The claim owes a doctest pass for every lane it runs that is not doc-only or
curated, and whose selection reaches a member with a doctested library. The
pass runs the doctests of exactly that lane's build, unfiltered and serial.
The build is the lane's requests, features, `resolve`, profile, target,
rustflags, env and `build_packages`.

A configured `doc_only` entry of an equal build discharges the pass. Otherwise
the run derives the carrier itself and adds it as a lane, `ENTRY (doctests)`,
announced at the top of the run. brokkr lints nothing extra for it, since its
source lane's own clippy run covers the build. Equal builds share one carrier,
so a parallel lane and its nextest twin owe one pass. The carrier of a
`resolve = "alone"` lane runs only the packages that reach a doctested
library. A script check that turns doctests on or off changes what the run
owes (see `brokkr man check invocation-selection`).

Serial lanes run no doctests inline under a complete claim. So every doctest
runs once per tested build, and never under a lane's `skip` or `only`. A
derived carrier honours a library manifest's `doctest = false`. Cargo's
`--doc` would test that library anyway, so brokkr leaves it out and records
that in the doctest block. Converting a lane to `parallel` or
`harness = "nextest"` therefore never drops its doctests from the gate.

A `[[quarantine]] category = "doctests"` entry suppresses every derived
carrier, and the run names what it suppresses; configured `doc_only` entries
still run.

A complete claim that owes doctests also needs one workspace-shaped carrier,
configured or derived: `packages` empty, with `test_exclude_packages` allowed
and reported. The derived carriers cover every tested build, but a member no
lane selects is in none of them. Its doctests would stop running unseen,
since the audit can't enumerate doctests. A workspace whose members have no
doctested library owes neither.

## test

The optional `[test]` table holds project-wide test settings: a default cargo
package, a default validation profile, a gate profile, and the doctest and
build-concurrency toggles. It also holds the named profiles, which reference
`[[check]]` entries selectively. This config sets the defaults and declares
two profiles:

```toml
[test]
default_package = "pbfhogg"
default_profile = "tier1"
gate_profile = "gate"
doctests = false

[test.profiles.tier1]
description = "Fast edit loop used by brokkr check (tier 1)"
sweeps = ["all", "consumer"]
skip = ["tier2::", "tier3::", "platform::", "serial::"]
include_ignored = false

[test.profiles.full]
sweeps = ["all"]
include_ignored = true
```

The `[test]` keys are:

- **`default_package`**: the cargo package `brokkr test` passes to
  `cargo test -p` when you give no `-p` or `--package`. The order is the CLI
  `-p`, then `[test].default_package`, then the project's built-in CLI
  package, then an error.
- **`debug`** (default `false`): flips `brokkr test`'s cargo profile from
  release to dev. Use it when the project's tests aren't profile-sensitive
  and the faster compile is worth more than the faster run. CLI flags win:
  `--debug` forces dev and `--release` forces release, and the key decides
  only when you pass neither. It is the project-wide default, not a rule: a
  `[[check]]` entry's own `profile` sits between it and the CLI flags, so a
  sweep that must run optimized still does under `brokkr test`. It doesn't
  affect `brokkr check`, whose test phase builds dev unless the sweep's
  `profile` says otherwise.
- **`doctests`** (default `false`): see doctests key below.
- **`serial_builds`** (default `false`): see serial_builds below.
- **`default_profile`**: the validation profile `brokkr check` uses when you
  pass no `--profile`. With no profile config, `brokkr check` runs every
  `[[check]]` entry without libtest filters. With no `[[check]]` either, it
  falls back to a single `--all-features` sweep.
- **`gate_profile`**: the profile `brokkr check --gate` runs. Load requires
  it to exist and to declare `certifies = "complete"`, so docs and hooks can
  say `brokkr check --gate` and stay correct through profile renames.

The legacy `[test.sweeps.*]` map is rejected at parse time. Sweeps live in
`[[check]]` entries, and profiles reference them by name. The sweep-selection
ladder `brokkr check` uses, and how `brokkr test` diverges from it, are in
`brokkr man check`.

### doctests key

The `[test] doctests` key decides whether `brokkr check`'s serial lanes run
doctests inline, outside a complete claim. It is off by default for cost:
rustdoc compiles and runs doctests in a pass of its own, apart from the test
build. Before edition 2024 it compiles each example separately. Edition 2024
merges the compatible ones, but `compile_fail`, `standalone_crate` and the
like still compile alone, which can make doctests too slow for the edit loop
in a project with many examples.

The gate checks them instead. A `certifies = "complete"` profile ignores
this key and runs every tested build's doctests in doctest carriers, unless a
`[[quarantine]] category = "doctests"` entry suppresses them (see doctests
above).

With the key `false`, each sweep builds and runs what `cargo test --tests`
selects, with no doctests, unless it already has a target selector (`--test
NAME`), which then decides the targets. With `true` a serial sweep runs its
doctests after its tests, also when a test failed. A target selector
suppresses the default doctest pass; a positional Cargo test name only filters
it.

With the key `false`, a run outside a complete profile skips doctests unless
a `doc_only` entry or a forwarded `--doc` selects them, and brokkr doesn't
warn. So a project that never runs a complete profile leaves its doctests
unchecked, unless it sets this key or selects them explicitly. No per-entry
or CLI switch overrides the key, and `brokkr test NAME` is unaffected. More
is in `brokkr man test-lanes`.

### serial_builds

The `[test] serial_builds` key (default `false`) runs every cargo invocation
of `brokkr check`'s clippy, rustdoc and prepare-build steps one after
another. By default they run as one chain per target directory, the chains
concurrent. The sweeps of a workspace share a directory, so there is more than
one chain only where a sweep's `env` makes Cargo resolve another.

A build script can write outside its `OUT_DIR`, into the source tree or a
shared directory. Set this key if your build scripts do that.

A configured cargo build dir (`CARGO_BUILD_BUILD_DIR`, `build.build-dir`)
can hold intermediates for several target dirs. Check schedules one chain
when it sees that setting:

- for clippy and rustdoc, when any lane they run sees one
- for the prepare builds, when a tested lane does

So a `[[lint_sweep]]` `env` reaches only the first. If brokkr can't fully
inspect the cargo config, it also uses one chain, and cargo reports
unreadable or invalid config files when the build runs.

### profiles

A `[test.profiles.NAME]` table declares a test selection layered onto one or
more `[[check]]` entries. Its fields are:

- `sweeps` (required): a list of `[[check]]` entry names.
  brokkr reports each occurrence in order, including inherited repeats.
  See `brokkr man sweeps parallel-overlap` for execution order.
  A repeat gets a numbered label such as `all (2)`, after any lane
  qualification. Reports, the `--json` trailer and `brokkr test --sweep` all
  use it. A repeat never takes the name of a `[[check]]` entry or of a
  `[[lint_sweep]]` the run includes. Repeats share the entry's recorded test
  times.
- `tests`: `--test NAME`
- `lib_tests`: `--lib`
- `exclude_tests`
- `only`: a positional substring filter
- `skip`
- `include_ignored`
- `test_threads`
- `env`
- `isolation`, `lanes`, `certifies`, `skip_phases`, `extends`: see below
- `description`: optional string metadata that leaves test selection unchanged

`extends = "OTHER"` walks the chain with cycle detection. Collections are
replaced, with the child winning, and `env` merges key by key.

Profiles use Rust module paths as the annotation surface. `only` and `skip`
translate directly into cargo substring filters and `--skip`.

### filters

A `skip` entry is either a bare substring (libtest `--skip`) or a
package-qualified table, such as
`{ package = "nautilus-infrastructure", pattern = "serial_tests::" }`.
Libtest sweeps require `isolation = "process"` on the profile so brokkr can
filter the enumerated tests by package. Sweeps with `harness = "nextest"`
apply package filters directly. Leave `isolation` unset for those sweeps.
A test name existing in both a skipped and an unskipped
package is a reported collision, never half-obeyed.

`skip` and `only` substrings must be at least four characters, in a profile
or a `[[check]]` entry alike; for a qualified skip, the floor is on the
`pattern` half. Shorter is a load error. A substring that short matches
nearly every test name, so it suppresses or selects tests nobody chose while
still matching something. That is the one dead-filter shape the `coverage`
phase can't detect. The fix is the substring you meant, and there is no
opt-in for a broad filter.

On configured sweeps a filter that matches no test fails `brokkr check`
wherever brokkr can judge it. An ad-hoc sweep warns when an inherited
filter matches nothing.

Under a `certifies = "complete"` profile, the
`coverage` phase asserts every `skip` and every `only`, profile-level and
entry-level alike, each individually, against the enumeration. It reports a
dead one with the block it was written in.

brokkr judges a filter against the sweeps it applies to. An entry's filter is
judged against the lanes running that entry, and a profile's filter against
every sweep the profile runs. So a profile-level skip naming a test outside a
package-scoped sweep is live as long as some sweep of that profile runs that
test.

The rule matches the one for a stale `[[quarantine]]` entry, for the same
reason. A filter selecting nothing is a name that drifted, and a dead `only`
leaves its lane evaluating nothing while still reading as a gate. Under any
other profile, brokkr makes the same judgement from each lane's own
unfiltered listing where that evidence is sound, and fails a green test
phase. So a `skip` left behind by a rename fails the run that contains the
rename.

The rule complements the test phase's `zero tests ran` refusal, which
catches a sweep whose filters together select no work at run time. A live
sibling `only` hides a dead one from that refusal. A filter that is live on
the wrong test passes both; `required_tests` names the test itself (see
required_tests above). More is in `brokkr man test-lanes`.

### isolation

`isolation = "process"` on a profile runs each of its tests in a process of
its own. brokkr builds the sweep once, then executes the prebuilt test binary
directly for each selected test, as `BINARY NAME --exact --test-threads=1`
under the environment cargo would give it. `--test-threads=1` serializes
tests inside one process per test binary, but it doesn't isolate them. Tests
touching process-global state, such as a global logger, need the
fresh-process guarantee that CI's nextest gives.

The cost is one process per test, one at a time, so size it for a serial
family of a dozen tests, not thousands. Process isolation requires
`test_threads` unset or 1, never runs doctests, and merges through
`extends`. Name filters and libtest options forwarded with
`brokkr check -- ...` apply, as `brokkr man test-lanes` describes.

### test_threads

`test_threads` over a `parallel` entry, any value, is a load error for every
profile, claimed or not. That holds whether the profile sets the key or
inherits it through `extends`. The error then names the parent, and since a
child can't unset an inherited value, either the key leaves the parent or
the child stops extending it.

On a parallel entry the budget alone decides concurrency, and the profile's
count is never consulted. `1` would ask for a serial run it doesn't get, and
any other value for a tuning that does nothing. brokkr refuses the pairing
whatever the budget, including one, because an unset budget resolves from
the host, and whether a config loads must not. The error names the profile
and the entry.

For `1`, reference a non-parallel twin instead: a `[[check]]` entry with the
same build shape and no `parallel` key. For any other value, drop the key.
Where the profile also runs plain libtest entries the count does drive, keep
it on a profile of its own over those entries and compose the two with
`lanes`.

### lanes

`lanes = ["tier1", "serial"]` composes profiles as a list of runs. Each lane
resolves independently. brokkr reports each lane's sweeps in order,
with lane-qualified labels such as `tier1/default`. Either name may hold a
`/`, so two lanes can qualify to one label (lane `a` with entry `b/c`, lane
`a/b` with entry `c`). The first sweep keeps it and each later one gets
`LABEL (N)`, the lowest N from 2 that no other sweep's label and no
`[[check]]` entry's name holds. The clippy phase dedupes
on build shape, so two lanes sharing a `[[check]]` entry are linted once.

Lanes are the opposite of `extends`: tier1's `skip` and serial's `only`
contradict each other by construction, so no merge can express them. These
are load errors:

- a lanes profile with keys other than `lanes`, `certifies`, `skip_phases`
  and `description`
- a lane that doesn't exist
- a nested lane
- a lane declaring `certifies` itself, since the claim belongs to the
  composing profile

Under `certifies = "complete"`, no lane may use `extends` either (see
certifies below). `brokkr test` under a lanes profile keeps one
sweep per build shape, since it drops filters anyway.

### certifies

`certifies = "complete"` or `"partial"` declares what a green run of the
profile claims, and permissions derive from the claim:

- **`partial`**: may set `skip_phases`, a subtractive list of check phases
  validated against the phase names, and may use `-p` scoping. It prints
  `check partial` and exits 10 on success, so
  `brokkr check && git commit` fails closed.
- **`complete`**: prints `check complete` and exits 0. It rejects
  `skip_phases`, `-p` and `extends`, since an inherited filter set defeats an
  explicit claim.

A complete profile runs the coverage phase. Every pair of build shape and
test that no lane runs must be justified by a `[[quarantine]]` entry or be
`#[ignore]`d at the source, or the check fails as orphaned. It also runs
every tested build's doctests, unless a `[[quarantine]] category =
"doctests"` entry justifies their absence (see doctests above).

A profile without `certifies` uses binary exit codes and prints
`check passed`. `extends` doesn't inherit `certifies` or `skip_phases`.

## check_runtime

The optional `[test.check_runtime]` table makes brokkr judge how long a full
check took. Without the table brokkr compares nothing and prints nothing.
Choose either or both keys. For example, this enforces a 90s limit and a
25 percent tolerance over each host's baseline:

```toml
[test.check_runtime]
max_seconds = 90
tolerance_percent = 25
```

`max_seconds` is a positive integer. It applies from the first successful
full check and across all cache classes. `tolerance_percent` is a
nonnegative integer. It applies to warm runs, as soon as a comparable
baseline exists. Set it to zero to allow no slack over the baseline wall
time. When both limits apply, exceeding either fails the check.

Without `tolerance_percent`, the comparison with the baseline only warns. An
empty table gives you that warning and no enforced limit. See
[Runtime budget](commands/check.md#runtime-budget) for the baseline, what is
compared and history.

## quarantine

The `[[quarantine]]` array is the justification ledger for coverage
accounting, audited on every `certifies = "complete"` run. These entries
justify one test and the missing doctests:

```toml
[[quarantine]]
pattern = "test_twap_calculates_size_schedule_with_remainder"
issue   = "B14"
reason  = "expectation width-sensitive under unified 128-bit build"

[[quarantine]]
category = "doctests"
issue    = "B42"
reason   = "42/55 persistence doctests fail to compile"
```

The keys and rules are:

- An entry has exactly one of `pattern`, a test-name substring with libtest
  filter semantics, or `category`, whose only value is `"doctests"`.
  `issue` and `reason` are required: the issue ID turns the list into a
  countdown instead of a graveyard.
- `package = "PKG"` (optional, `pattern` entries only) restricts the entry to
  one package's pairs. Without it, a name-only pattern absorbs same-named
  pairs in every package. A test that later stops running for an unrelated
  reason would then count as accounted instead of orphaned. A `package` that
  isn't a workspace package justifies nothing, and `brokkr check --audit`
  names it without a build.
- A `pattern` entry justifying zero non-run pairs fails the check; delete it
  when the bug closes.
- A `doctests` entry suppresses the doctest carriers a complete run derives,
  whatever `[test] doctests` says. So no combination with that key or with
  `doc_only` entries is a load error. Every complete run under one names the
  carriers it suppressed, or says it suppressed none.
- The console groups pair counts by `issue` (see `brokkr man test-lanes
  coverage-policy-coverage`). Two patterns for the same issue can trade
  matches without changing the reported count.
