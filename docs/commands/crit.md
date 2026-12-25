# brokkr crit

`brokkr crit` runs criterion benchmarks and keeps their baselines. It isn't
project-gated: like `run`, `deps` and `clippy`, it works in any Rust repo
with criterion bench targets. This page covers measuring and comparing,
baseline names, the environment gate, the baseline store, the cargo
invocation, the toolchain, worktree isolation, and how criterion targets are
told from iai ones.

These are the forms the command takes:

```sh
brokkr crit                       # list the workspace's bench targets
brokkr crit NAME                  # measure, saving a baseline named for HEAD
brokkr crit NAME --commit REF     # measure REF in a worktree
brokkr crit NAME --replace        # measure, discarding what the baseline held
brokkr crit NAME --compare A B    # diff two stored baselines, sampling nothing
brokkr crit --baselines           # list what has been recorded
```

## Measuring and comparing

`brokkr crit` makes measuring and comparing two separate invocations.
`cargo bench` with no baseline flags writes to a baseline called `base` and
compares against whatever `base` held before, so every run destroys the
previous reference. That suits a tight edit loop but not a series of
commits, where the second measurement overwrites the first.

A measuring run always saves under a name. A comparison samples nothing:
criterion's `--load-baseline` reads the new side from storage instead of
measuring it. You pay for the measurement once per commit, then ask as many
questions of the result as you like.

A three-commit study is three measurements and as many comparisons as you
want:

```sh
brokkr crit black_scholes --commit 03062cce63
brokkr crit black_scholes --commit 8fa769d4eb
brokkr crit black_scholes
brokkr crit black_scholes --compare 03062cce 8fa769d4
```

`--compare A B` reads B against A: `A` is the reference and `B` the side
being judged, the same verb and argument order as `brokkr results
--compare`.

A comparison still builds and launches the bench binary. Sampling nothing
makes it cheap, not instant. It runs criterion in a scratch copy of the two
baselines, where criterion's output calls them `brokkr-a` (A) and
`brokkr-b` (B); brokkr's own line before the run names which is which.
A comparison refuses forwarded criterion flags that would make it run or
list benchmarks instead (`--test`, `--list`, `--profile-time`, `--help`)
or override the baselines brokkr sets, and a benchmark path that itself
uses one of those two names. A filter that matches no benchmark compares
nothing and still succeeds, as it does under plain criterion. A stored
result whose sample has no matching, non-empty `iters` and `times` refuses.
Cargo and Criterion write directly to the terminal streams. brokkr exits 1
when Cargo returns a failure. Criterion can report a benchmark it cannot
analyse and still exit successfully.

## Extending a baseline

Measuring into a baseline that already exists extends it: the benchmarks
this run measures replace their earlier results, and the others stay. That
is how you re-measure a commit after a noisy run, or measure its benchmarks
in several filtered runs.

Extending is allowed only while every field the baseline's stamp records
still holds for this run, since the stamp has to be true of every
measurement under the name; the baseline keeps its stamp. The run refuses
before measuring when a field moved, when it could not read a field the
stamp has, when the stamp is missing or unreadable, or when the baseline
was recorded by an older brokkr. `--replace` starts the baseline afresh
with this run's measurements and stamp. The old ones are discarded only
once the run has saved something, so a failed or empty run leaves them as
they were. Replacing is also how a baseline gains a field its first stamp
lacked, such as a compiler identity the probe could not read then.

## Baseline names

An automatic baseline name is the full Git commit ID. With `--commit`,
brokkr resolves the ref once before waiting for the lock and uses that ID
for the checkout. A measurement saves under that ID by default or under
`--name LABEL` when you supply a label.

For an automatic name in the live tree, brokkr checks HEAD and the tree
again just before it starts the build and once more after the run, before
it saves. A different commit ID requires a retry; an edit left in the tree
refuses the save, so measure under `--name` or commit first.

`--compare` accepts an exact stored label or a Git revision. A revision is
read in the checkout you run from, never in the `--commit` worktree, which
only supplies the bench harness. For a revision, brokkr looks for the full
ID first. It can also find a baseline saved under
an abbreviated ID if Git still resolves the prefix uniquely. To use an old
label with an ambiguous prefix, give its exact stored name.

For a run against the working tree, brokkr refuses a dirty tree unless you
pass `--name LABEL`. A label must be a single path component, since brokkr
joins it into its store and hands it to criterion for its own paths. An
absolute or `../` label would relocate both. A new recording also refuses a
label over 200 bytes, before measuring. It refuses `new`, `change` and
`report`, directories criterion writes itself, and a label spelled as a
full commit ID, which only the automatic baseline of that commit may take.
A label already in the store still compares.

brokkr never falls back to a `HASH-dirty` name, so an edit, measure, edit,
measure loop can't silently overwrite its own baselines: give each iteration
its own `--name`. `--name` also labels a baseline for a reason git can't
express.

## Environment gate

Each saved baseline gets a stamp of the environment that built it, and
`--compare` refuses two baselines whose stamps disagree. Without the gate,
criterion would report a confident percentage between, say, a
`-Ctarget-cpu=native` build and one from another toolchain, and a toolchain
bump easily outweighs a one or two percent effect.

brokkr reads the stamp, the lockfile digest aside, just before `cargo bench` starts, from the
environment that cargo is launched with, `[cargo_env]` values included. The
stamp records:

- the compiler's version, commit and host triple, as the compiler chain
  cargo runs reports them: the compiler `RUSTC` or `build.rustc` selects,
  behind any rustc wrappers, with cargo's `[env]`
- the CPU model
- any `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS` cargo gets
- a digest of the `$CARGO_HOME` cargo config
- a digest of every `.cargo/` config from the build root upwards
- a digest of the `Cargo.lock` at the Cargo workspace root, read once
  `cargo bench` returns, since cargo may update it while it resolves

In each directory brokkr digests the file cargo reads: the extensionless
legacy `config` when both it and `config.toml` exist (cargo warns and
ignores `config.toml`), otherwise whichever exists. The repo-local configs
matter as much as the user-level one. A project pins `target-cpu`, a linker
or target-specific rustflags there, cargo merges the two, and under
`--commit` such a file can differ between the sides you compare. Each
selected config also gets a separate digest for its nested includes. An edit to an included file or the appearance of
an optional include can change that digest even when the root file stays
the same.

`--lenient` downgrades the refusal to a warning, because "these differ and I
know why" is a legitimate position. Not being told is not.

The `Cargo.lock` digest is the exception: two commits legitimately differ
in their lockfiles, so `--compare` only warns that the bytes differ and
that dependency resolution may account for part of the delta. Extending a
baseline that recorded one requires the same bytes after the run, and
refuses before saving otherwise. The digest records the file's bytes after
the run, not which versions the build used, and a `resolver.lockfile-path`
override is outside it.

The gate has these limits:

- No stable cargo interface exposes the flags set in
  `~/.cargo/config.toml`, so the stamp records a digest of the file rather
  than the flags. It can say the file changed, not which flag. That is
  enough to refuse a comparison.
- "Not there" is a reading and "could not read" is not. An unset
  `RUSTFLAGS` or `CARGO_ENCODED_RUSTFLAGS`, a missing user cargo config and
  a build root with no `.cargo` config are recorded as `(unset)` or
  `(absent)` and compared like any value. Unset against set, or a config
  added between two commits, refuses. An ancestor above the build root
  stays one-sided when absent, since a `--commit` worktree's parent
  directories aren't the live tree's.
- brokkr compares only the fields both stamps recorded. A field one side
  never had isn't a difference, so a new field doesn't invalidate every
  existing baseline. A reading that failed, such as a digest brokkr
  couldn't compute or a CPU model the host doesn't report, doesn't refuse
  on its own. brokkr warns when the compiler probe fails. Older stamps
  recorded the `rustc` on `PATH` under other field names, so against one of
  them the compiler isn't compared at all.
- A stamp that exists but can't be read (permissions, I/O) or isn't one
  brokkr wrote (empty, a line without `=`, a repeated key) isn't a pass:
  `--compare` refuses, since the environments were never checked.
  `--lenient` downgrades that to a warning like any other mismatch.
- A flag variable a stamp line can't carry exactly refuses the run: one
  that isn't UTF-8, holds a line break, or is literally `(unset)` or
  `(absent)`.
- A cargo config `[env]` entry that forces `CRITERION_HOME`, or a
  `[cargo_env]` entry for it, refuses the run, since criterion would use
  another store than the one brokkr checks. A Cargo config brokkr can't read,
  or whose `[env]` it can't merge, refuses for the same reason. Both apply to
  measuring and to `--compare`, and `--lenient` doesn't lift them. A harness
  that sets its own criterion output directory is beyond what brokkr can
  check.

## Baseline store

Each baseline has its own directory, `.brokkr/bench/labels/LABEL/`,
holding its stamp and its own criterion tree. A measuring run never writes
there directly: criterion runs in a staged copy, `labels/.stage`, and
brokkr swaps the whole directory into place in one step once the run has
saved something. A run interrupted before that swap leaves the baseline as
it was; after it, the baseline is the new one. The next run clears the
stage. A measuring run's HTML report, when criterion writes one, moves with
the baseline; a comparison's is written into a scratch copy and not kept.
Brokkr checks capacity in `labels/` before creating the stage. See
`brokkr man clean` for the disk gate.

A symlink in a criterion tree brokkr copies from, or in the staged tree
after the run, refuses, as does a symlinked `labels`, `bench` or `.brokkr`
directory. Criterion never creates a link itself. A benchmark name that
Criterion leaves unsanitised is outside this check.

Baselines recorded by older brokkr, in the shared
`.brokkr/bench/criterion` with stamps in `.brokkr/bench/stamps/`, still
list and compare. A new run never adds to one: measure under another name,
or pass `--replace` to record it afresh in the new layout, which then takes
the name.

`.brokkr/` is anchored to the project root, the directory holding
`brokkr.toml`, like every other brokkr state directory, not to the build
root where cargo runs. When the config sits one level above the working
directory, to drive a checkout that isn't yours, baselines stay in the
parent and the foreign repo gets no untracked files.

Neither `brokkr clean` nor `cargo clean` removes the baselines.

`--baselines` lists the baselines of both layouts with their stamps, not
criterion's directory tree. It takes no lock, so a run publishing at the
same moment can be missed.

## Empty runs

A measuring run that measured nothing is refused. Criterion exits 0 when the
filter after `--` matches no benchmark, so a mistyped filter or a renamed
benchmark id would otherwise save an empty baseline, stamped as if it were
real.

Every benchmark criterion measures writes `BENCHMARK_ID/new/` and copies
it to `BENCHMARK_ID/NAME/` for baseline `NAME`. brokkr counts a benchmark
as saved when the copy's `estimates.json`, `sample.json` and
`benchmark.json` match the fresh ones and read as whole JSON files. A run
that saved none is refused with `cargo bench saved nothing into baseline
...`. Any one of the three files directly under `new/` marks the benchmark as
measured, and one whose set is incomplete or doesn't match is refused naming
it. brokkr also checks the staged baseline for incomplete results before
publishing. Whichever check refuses, the baseline is left as it was. If every save is refused this way after a
criterion upgrade, criterion has moved those files.

Stored results are keyed by criterion's benchmark ID. Two bench targets
that register the same ID share it, as they do under plain criterion.

## Cargo invocation

brokkr builds and runs one bench target with this command:

```text
cargo bench -p OWNING_PACKAGE --bench TARGET --no-fail-fast
  -- CRITERION_ARGS
```

brokkr uses Cargo's bench profile and default features. This command has no
CLI feature surface and inherits no host features.

brokkr derives `-p` from the bench target's own package; you never supply
it, and each invocation builds one bench target, which avoids the link
failure several targets with mixed `panic` strategies can cause. When
several packages have a bench target of the same name, name the one you
mean as `PACKAGE/TARGET`; the index lists shared names that way.

brokkr forwards everything after `--` to the criterion harness untouched.
That is where `--sample-size`, `--measurement-time` and `--noise-threshold`
go when an effect sits near the noise floor.

## Toolchain

`crit` takes the global lock, so brokkr moves a `disable_toolchain`
project's pinned `rust-toolchain.toml` aside while cargo runs, the same
mechanism every build path uses. Under that lock, a run that samples into a
baseline refuses while a `brokkr serve` server is live, since a serving
process perturbs the measurement. `--compare` and `--baselines` sample
nothing and aren't refused (`brokkr man serve`).

The move renames the pin to a `.brokkr-disabled` sidecar, which `git status`
shows as a deletion plus an untracked file while cargo runs. brokkr
recognizes its own move, and a filtered cargo config, at the repository
root and in the build directory, a workspace member included, so neither
makes a run read as dirty while the sidecar still holds the committed pin.
A `--commit` run leaves the live root's pin alone
and moves the worktree's pin instead.

## Worktree isolation

A `--commit` run builds in a persistent worktree. `brokkr crit` uses its
target directory for final artifacts and intermediate work, as described in
`brokkr man config worktree_keep`. It sits under the project's own target
at `TARGET/brokkr-worktrees/CHECKOUT_KEY/SLOT_ID`. The worktree slot's
`.brokkr-target` link points there, and crit refuses to run if it points
anywhere else.

The isolation applies even on a host that points every checkout at one
shared target dir. It stops cargo from reusing another commit's bench binary
and measuring it under the requested commit's name. The cost is a full build
per worktree.

brokkr doesn't announce the isolation on every run, since it is the same
each time. Its narration goes to `crit`'s run log,
`.brokkr/check-logs/crit-MS.log`, pruned on its own to the newest few.

Worktrees persist and are reused, so the cost is one cold build per commit
rather than per run. They are also expensive to keep, since the isolated
`target/` is the bulk of a worktree's footprint. Cutting a new one first
evicts the least recently used beyond `worktree_keep` (default 6). Eviction
costs a rebuild, never data, since baselines live in `.brokkr/bench/`, not
in the worktree. See `brokkr man config worktree_keep`.

Not recompiling is correct when you re-measure a commit whose worktree
already built: that is why worktrees persist. The isolation makes a skipped
rebuild safe, so a fast run isn't by itself a symptom.

## Criterion versus iai

brokkr can't tell a criterion bench target from an iai or plain libtest one
without building it, so the index lists every bench target. A baseline verb
aimed at a non-criterion target fails when the child rejects the flag. In a
workspace that mixes the two, the target names are your only guide.
