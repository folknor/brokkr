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

Measuring into a label that already exists extends it: the benchmarks the
run measures replace their earlier results and the rest stay, as criterion
itself does. A label's stamp must hold for every measurement it covers, so
extending is allowed only while every field the stamp records holds for the
new run too, and the label keeps the stamp it has. Anything else, a
differing value, a field the run could not read, a stamp that is missing or
unreadable, or a label only the older layout holds, refuses before
anything runs. `--replace` is the asking: it starts the label afresh with
the run's own stamp, the old measurements discarded only once the run has
saved something. Replacement is also how a label gains a field its first
stamp could not record.

## Baseline naming

Automatic names use the full Git object ID. Fixed-width prefixes can collide
and cause saves to overwrite another commit's data. `--compare` takes exact
stored names and can find an old abbreviated label by revision when its
prefix uniquely identifies the commit in the repository.

brokkr resolves a `--commit` ref to a full ID once before the lock and uses
that ID for the checkout. Automatic measurement naming uses the same ID
even if the ref moves during the lock wait. A named measurement saves under
`--name LABEL`. In comparison mode, the checkout supplies the harness and
the `--compare` arguments select the stored baselines.

Live automatic naming compares full HEAD IDs around the status and policy
blob reads. Under the lock it reads HEAD, dirt and HEAD again twice: just
before the benchmark is built and after it returns, before anything is
published, so an edit left in the tree during the lock wait, the build or
the run refuses the save. These are endpoint checks. The lock coordinates
brokkr commands, so an edit made and undone between two reads, or a
checkout that moves away and back, can still race the measurement. A
`--commit` label names the revision brokkr admitted into its own slot and
is not rechecked: what a build script then writes into the slot is part of
building that revision.

A `--name` label is the operator's. A new recording refuses one spelled as
a full-length object ID, which only the automatic recording of that commit
may take, and `new`, `change` and `report`, which criterion writes beside
every saved result. Reusing a `--name` label across different code under
one environment is not detected.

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

The stamp is read before cargo starts, from the environment the launch is
frozen with: the launch is prepared once, `[cargo_env]` evaluated, and the
stamp's flag variables, compiler probe and config record all read that
environment, which the build and the benchmark then both use. A stamp read
after the run, or from brokkr's own environment, describes a different
invocation the moment the two differ.

The one reading taken after the run is `cargo_lock`, the digest of the
`Cargo.lock` at the workspace root Cargo metadata reports, whatever seeded
it, since Cargo may amend the file while it resolves. It observes the file's
bytes after the run, not the resolution the build used, and a
`resolver.lockfile-path` override is outside it. Extending a label that
recorded one requires the same post-run bytes, a missing reading included,
and refuses before publishing otherwise; a label without one keeps its
stamp and leaves the lockfile unjudged. `--compare` only notes a differing
`cargo_lock`, since two commits legitimately differ in their lockfiles.

The stamp's comparison rules each prevent a specific false answer:

- A digest of a cargo config stands in for its flags, because no stable
  cargo interface exposes them. Saying the file changed is enough to refuse.
  The include digest uses the shared Cargo config reader to find nested
  includes in precedence order. It hashes their paths relative to the config
  directory and their bytes. A separate field keeps old root digests comparable.
  Each file is read once: the root digest, the include graph, the include
  digests and the chain the compiler probe runs under come from the same
  bytes, so an edit during capture, the probe's own wrapper included, can't
  pair an old root with a new include tree or a compiler with a config it
  wasn't probed under. The reader records absence when selecting files,
  before the compiler probe runs.
- "Not there" is a recorded value (`(unset)`, `(absent)`), so unset against
  set refuses. "Could not read" is not a value and doesn't refuse on its
  own. Compiler probe failures warn and omit their fields. A failed
  config or include read or environment merge refuses measurement and
  comparison because brokkr cannot verify `CRITERION_HOME`.
- Only fields both stamps recorded are compared, so adding a stamp field
  never invalidates the existing baselines.
- The compiler identity is the `-vV` of the chain cargo runs, under the
  `chain_` keys. Old stamps recorded the `PATH` rustc as `rustc`, `host` and
  `rustc_commit`; reusing those keys would compare two different
  observations, refusing a pair that built with the same wrapped compiler
  or passing one that did not. With new keys an old-new pair leaves the
  compiler unjudged.
- A stamp that exists but can't be read refuses, since the environments
  were never checked. Parsing is strict: an empty stamp, a line without
  `=`, an empty or repeated key is not one brokkr wrote, and an empty one
  would pass every comparison. Values compare as written, untrimmed.
- A value a stamp line cannot carry exactly refuses the capture: non-UTF-8
  (a lossy form lets two values compare equal), a line break, or the
  literal spelling of `(unset)` or `(absent)`.
- A Cargo config `[env]` that forces `CRITERION_HOME`, or a `[cargo_env]`
  entry that sets or removes it in the frozen launch environment, refuses,
  since
  criterion would then read and write outside the store whose stamps were
  checked. A harness that sets its own output directory is outside the
  contract.
- Ancestor configs above the build root pair by depth and stay one-sided
  when absent, since a `--commit` worktree's parents are not the live
  tree's. A schema version is not recorded: explicit absence values made
  it unnecessary, and old stamps simply lack the newer keys.

## Baseline location

Each label has its own home, `.brokkr/bench/labels/LABEL/`, holding its
stamp `stamp.txt` and its criterion tree `criterion/`. Only runs saving that
label write there. A tree criterion shares between labels cannot be
divided safely, because criterion maps benchmark IDs to nested paths: `G/L`
can be both benchmark `G`'s result under label `L` and the parent of
benchmark `G/L`'s results, so moving or deleting one label's results there
can take another's with it.

A measuring run never writes a live home. It builds a staged home at
`labels/.stage` (no label starts with a dot), seeded for an extension with
copies of the label's results, runs criterion there, checks the staged
tree holds only real directories and regular files, writes the stamp into
it last, and publishes it with one rename: no-replace for a new label,
exchange over an existing one. The stamp and its data move together, so a
reader finds one whole generation; the rename is the commit point, so an
interruption after it leaves the new home. The contract is interruption,
not power loss: the staged tree is not synced before the rename. A run counts as saved only for a benchmark whose
fresh `BENCH/new/` scratch and `BENCH/LABEL/` hold the same
`estimates.json`, `sample.json` and `benchmark.json`, each a whole JSON
object, so the data a comparison loads is the run's own and readable
(criterion logs a failed write and carries on, so a torn scratch file can
be copied faithfully). Any one of those direct scratch files requires
the complete matching set. No such files means an empty run. brokkr also
projects the staged label before publication to check seeded results too. The seed
never carries scratch, so a stale earlier run cannot count.

A comparison builds a scratch home in the same place holding copies of
exactly the two labels' results, under internal names, and runs criterion
there, so the live homes are never written and a result missing from one
side's generation stays missing rather than coming from another. Reading a
label's results out of a tree is projection: a real directory named for the
label that directly holds `estimates.json` and `sample.json`, only its
direct files copied, the whole plan checked for file and directory
collisions before anything is copied. A link anywhere refuses, and so does
a directory of the label's name holding only part of a result. Criterion
reads an existing `BENCH/NAME` as a result for `BENCH` and logs and
continues when its files fail to load, so a comparison refuses a benchmark
path using one of its internal names, and forwarded flags that run or
list benchmarks or set baselines, and a sample without matching,
non-empty `iters` and `times`. Beyond that the payload schema is
criterion's: brokkr supplies the checked baselines and returns criterion's
exit status, and a benchmark criterion fails to analyse is criterion's to
report, which it does by logging and carrying on. A filter selecting
nothing still exits 0, as under plain criterion. Stored
results are keyed by criterion's benchmark path, which two bench targets
can share, the same as plain criterion.

The older layout, every label in one shared `.brokkr/bench/criterion` beside
`stamps/LABEL.txt`, stays readable for comparison and listing. Nothing
writes it, and a measuring run never extends a label found only there. A
current-layout home owns its name even when its stamp is missing, so a
replacement never rolls back to older data. Keep these paths stable so
comparisons can find existing baselines and stamps.

`.brokkr/` is anchored to the project root, not the build root, so driving a
checkout from a config one level up leaves the foreign repo with no
untracked files. That also keeps the build root's cleanliness, which decides
whether a baseline may be named after its commit, unaffected by crit's own
writes.

`--baselines` lists label names from both layouts, not criterion's tree,
unlocked and best effort. The saved-results check and projection are the
only places brokkr reads criterion's tree, and a layout change there
refuses every save rather than accepting empty ones.

## Cargo invocation

The build-purpose resolver in `src/build_purpose.rs` selects the bench profile
and default features. The front end builds the benchmark, and brokkr starts it
with the outcome's launch command and `--bench`. Discovery and the build share
the worktree directory pins from `src/build_purpose/environment.rs`. `-p`
comes from the bench target's own package, never the caller: building several
bench targets in one cargo invocation can link a crate declaring `panic =
"abort"` against a harness compiled to unwind, which fails at link time.
Deriving the package makes the one-crate-at-a-time rule structural. A target
name several packages share is selected as `PACKAGE/TARGET`, which no package
or target name can spell otherwise. Criterion knobs (`--sample-size`,
`--measurement-time`, `--noise-threshold`) pass through after `--` and are
never fixed by brokkr, because a near-noise-floor effect needs them tuned per
study.

## Toolchain pin and dirty check

Taking the global lock moves a `disable_toolchain` project's
`rust-toolchain.toml` aside as a `.brokkr-disabled` sidecar, which `git
status` sees as a deletion plus an untracked file. Tree policy edits the
build directory, which can be a member below the repository root, and the
measurement status read recognizes brokkr's own edits both at the root and
in the build directory it is asked about, with untracked `.brokkr` state
there and in the directories above it. So the dirty-tree check runs before
the lock, where it decides the name, and again under the lock (see
Baseline naming). Recognition is by shape and committed bytes, not by the
hold: a hand-made copy of brokkr's edit is the same tree, and what the edit
changes, the compiler and the Cargo config, is recorded in the stamp. A
`.cargo` linked outside the build directory is not recognized and reads as
dirt where status sees it. A `--commit` run leaves the live root's pin
alone and moves the worktree's pin once the checkout exists.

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
