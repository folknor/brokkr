# crit design

This page records the decisions `brokkr crit` is built on, each with the
failure it prevents, so a change knows what it must keep. How the command is
used is in `docs/commands/crit.md`.

## Separate measure and compare

`cargo bench` with no baseline flags writes to `base` and compares against
whatever `base` held, so every run destroys the previous reference. crit
makes a measuring run always save under a name and makes comparison a
separate invocation that samples nothing (criterion's `--load-baseline`).
The expensive work happens once per commit. A change must not add a mode
that measures into a name another run already owns without being asked.

## Baseline naming

Automatic names use the full Git object ID. Fixed-width prefixes can collide
and cause saves to overwrite another commit's data. `--compare` takes exact
stored names and can find an old abbreviated label by revision when its
prefix uniquely identifies the commit in the repository.

Live automatic naming compares full HEAD IDs around the status and policy
blob reads. It checks HEAD again after the lock wait and bench discovery.
The lock coordinates brokkr commands. External changes after the latest
read, edits under the same HEAD and a checkout that moves away and back can
still race the measurement.

A dirty tree is refused rather than named `HASH-dirty`. Edit, measure, edit,
measure is the most common way to use the command, and a dirty-suffixed name
would let each iteration silently overwrite the last. A `--name` label must
be one path component because brokkr joins it into its store and hands it
to criterion for its own paths; an absolute or `../` label would relocate
both.

## Environment stamp

A criterion baseline has no record of how its code was built, and criterion
reports a confident percentage between incomparable baselines. At the effect
sizes crit exists to resolve, a percent or two against criterion's 1%
default noise threshold, a toolchain bump is larger than the signal. Hence
the stamp, and `--compare` refusing on a mismatch.

The stamp's comparison rules each prevent a specific false answer:

- A digest of a cargo config stands in for its flags, because no stable
  cargo interface exposes them. Saying the file changed is enough to refuse.
  The include digest uses the shared Cargo config reader to find nested
  includes in precedence order. It hashes their paths relative to the config
  directory and their bytes. A separate field keeps old root digests comparable.
  Each file is read once: the root digest, the include graph and the include
  digests come from the same bytes, so an edit during capture can't pair an
  old root with a new include tree.
- "Not there" is a recorded value (`(unset)`, `(absent)`), so unset against
  set refuses. "Could not read" is not a value and doesn't refuse on its
  own. Failed include reads and compiler probes warn and omit their fields.
- Only fields both stamps recorded are compared, so adding a stamp field
  never invalidates the existing baselines.
- The compiler identity is the `-vV` of the chain cargo runs, under the
  `chain_` keys. Old stamps recorded the `PATH` rustc as `rustc`, `host` and
  `rustc_commit`; reusing those keys would compare two different
  observations, refusing a pair that built with the same wrapped compiler
  or passing one that did not. With new keys an old-new pair leaves the
  compiler unjudged.
- A stamp that exists but can't be read refuses, since the environments
  were never checked.

## Baseline location

`CRITERION_HOME` points at `.brokkr/bench/criterion`. brokkr keeps its
environment stamps in the same `.brokkr/bench/` store. Keep these paths
stable so comparisons can find existing baselines and stamps.

`.brokkr/` is anchored to the project root, not the build root, so driving a
checkout from a config one level up leaves the foreign repo with no
untracked files. That also keeps the build root's cleanliness, which decides
whether a baseline may be named after its commit, unaffected by crit's own
writes.

`--baselines` lists brokkr's stamp store, not criterion's tree, so a
criterion layout change can't break the listing. The empty-run check, which
looks for `BENCHMARK_ID/NAME/estimates.json`, is the one place brokkr reads
criterion's tree, and a layout change there refuses every save rather than
accepting empty ones.

## Cargo invocation

The build-purpose resolver in `src/build_purpose.rs` selects the bench
profile and default features. Discovery and `cargo bench` share the
worktree directory pins from `src/build_purpose/environment.rs`.
`-p` comes from the bench target's own package, never the caller:
building several bench targets in one cargo invocation can link a crate
declaring `panic = "abort"` against a harness compiled to unwind, which
fails at link time. Deriving the package makes the one-crate-at-a-time rule
structural. Criterion knobs (`--sample-size`, `--measurement-time`,
`--noise-threshold`) pass through after `--` and are never fixed by brokkr,
because a near-noise-floor effect needs them tuned per study.

## Toolchain pin and dirty check

Taking the global lock moves a `disable_toolchain` project's
`rust-toolchain.toml` aside as a `.brokkr-disabled` sidecar, which `git
status` sees as a deletion plus an untracked file. So crit resolves the
baseline name, and runs the dirty-tree check, before it takes the lock,
while only you could have dirtied the tree. A `--commit` run leaves the live
root's pin alone and moves the worktree's pin once the checkout exists.

## Worktree target isolation

A `--commit` run pins `CARGO_TARGET_DIR` and, where Cargo can represent the
path, `CARGO_BUILD_BUILD_DIR` to `TARGET/brokkr-worktrees/CHECKOUT_KEY/SLOT_ID`.
On a host that points every checkout at one shared target dir, the artifact
path doesn't encode the worktree. Cargo's freshness check uses mtimes, and
a reused worktree's sources can be older than an artifact a later commit
built. Cargo would then skip the rebuild and the run would measure another
commit's code under the requested name. The isolation costs a full build
per worktree.

## Criterion and iai targets

Nothing in cargo metadata or the manifest tells a criterion bench target
from an iai or plain libtest one: both are `kind: ["bench"]` with `harness
= false`. The only reliable test is behavioral (criterion implements
`--list`, iai doesn't), and asking costs a build, so the index lists every
bench target and a non-criterion one fails when the child rejects a flag.
