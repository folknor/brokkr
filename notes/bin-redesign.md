# Redesigning [bin] and install

Unscheduled proposal. The inputs record the use cases that motivated it.
The launch section describes the implementation the proposal would build on.

## Why

Several tickets ask to declare a program's build and arguments together.
Each invocation currently resolves those inputs from its own arguments and
config. The proposal would let a project define a reusable way to build and
run a named program.

## Inputs

These were the use cases when the redesign was proposed.

- **A program has a fixed way it must be built** (brokkr#203). piners runs
  its corpus tool as `brokkr run --profile corpus --with corpus-harness
  corpus`, and the tool records `cargo:corpus` as the harness profile. Nothing
  makes that true: `[bin] debug = true` defaults `run` to dev, and one profile
  applies to every package of the invocation. A forgotten `--profile` stores
  dev timings as corpus ones. The config should own the profile of a named
  program, its with-targets included, and the CLI should refuse to contradict
  it.
- **A program's name is its whole invocation.** `brokkr run corpus` should
  mean `brokkr run --profile corpus --with corpus-harness corpus -- run`, and
  `brokkr run corpus --all` should append `--all` after that, giving
  `... corpus -- run --all`. Today nobody types the long form the same way
  twice, and a forgotten piece is the #203 failure.
- **A consumer knows what it was handed** (brokkr#200). `run --with` passes
  the peer's executable paths. The consuming program wants the resolved
  profile, commit, dirty state and feature selection as well.
- **Any commit can be built and run** (brokkr#199). Bisecting a piners
  divergence needed a `src/bin` diagnostic at an older commit.
  `run --commit` now builds a target from that commit. Which config declares
  a named program for an old commit is still open.
- **Install-time actions.** brokkr itself needs `brokkr guard --install` and
  `brokkr-results-server deploy` after installing, and bz needs `bz deploy`.
  `[[install]]` now supports ordered copy and run steps, including
  post-install commands.
- **A program can live in a nested workspace** (brokkr#214), with `--with`
  still resolving against the root workspace. In a declaration, that is a
  manifest or workspace field per program. The two builds need to preserve
  their own working directories, cargo config chains and target directories.

## Shape

**Declarative TOML for what a program is**: package, bin, profile,
features, rustflags. It must be readable without running anything: refusing a
conflicting `--profile` before a build, `install --names`, help visibility
and the project gate all read config that way.

**A program entry is its own alias.** There is no separate alias namespace:
`[program.corpus]` declares the build (profile, with-targets) and a fixed
leading `args` list, here `["run"]`, and `brokkr run corpus` runs exactly
that. Once brokkr sees a program name, every later token is appended to
the program's arguments, so brokkr's own flags go before the name. A flag
that contradicts the declaration, such as `brokkr run --profile dev corpus`,
is refused before the build. One name means one way to build and run it,
which is #203 with the arguments included. A program name may match the name
of a different bin in the workspace, and the entry wins. `run` warns when a
name resolves to an entry while a bin of that name exists, naming the bin. It
warns at resolution, not at config load, so a project's every other command
stays quiet. `--bin NAME` skips program lookup and runs the bin raw, which
reaches a hidden bin and also runs a declared program without its fixed
arguments.

The build often depends on the program's own subcommand, so one flat entry per
invocation is the wrong grain. piners runs `corpus -- run|bless` as `--profile
corpus --with corpus-harness`, but `corpus -- reseed|results|verify|clean`
as plain dev. elivagar runs `elivagar-devkit -- tilegen|ocean-build` with
`--with elivagar`, but `archive` and `clean` without it. pbfhogg is the simple
case, one fixed with-target per bin (`--with pbfhogg pbfhogg-verify`). The
shape is a table keyed on the first program argument, still declarative so
`--names`, help and the pre-build refusal can read it:

```toml
[program.devkit]
bin = "elivagar-devkit"

[program.devkit.command.tilegen]
with = ["elivagar"]
```

`brokkr run devkit tilegen --dataset denmark` applies the `tilegen`
declaration over the program's; `brokkr run devkit archive` gets the bare
program.

What the declaration owns is narrower than "every flag". The profile and the
with-target's identity are owned, and a contradicting flag is refused. The
commit, `--with-commit` and extra `--features` stay per-invocation axes and
combine with the declaration. pbfhogg's `--with pbfhogg --with-commit REF
pbfhogg-verify` is its A/B axis, and piners' `--release --features
vortex-bench|hotpath|spill-profile bench` varies the instrument for each call,
which is why run.md has no feature default.

The proposal also considers Lua for post-install actions, deploys, smoke
checks and multi-step builds such as codegen and bundling. It could use the
same VM as script benches. Existing `[[install]]` steps already cover copy
and run actions.

A script drives a declared build through a builtin and never calls cargo
itself, so every build still goes through the lock, the install stamp and the
recorded provenance. The builtin returns those facts, which answers #200 for
script consumers and for `--with` alike.

## Launching

The current launch contract is in "How a program is launched" in
`docs/commands/run.md`. The proposal would resolve a named program into
the build and launch inputs those paths already consume.

- Plain `run` and `run --commit` share a selection and environment between
  a captured build and a launching `cargo run` in `src/runnables.rs`.
  Runner preflight comes between them. brokkr reads any expected receipt
  after the launch returns an exit code.
- Script benches, `serve` and both sides of `run --with` use
  `BuildRecipe` and `ProbedRecipe` in `src/build.rs`. Each target gets
  its own build and probe with the same working directory, selection and
  Cargo environment. Runner preflight precedes that build. brokkr runs
  the snapshot with the environment Cargo computed.
- `brokkr build` prints a stable executable path. A caller that runs
  the path directly sets up its own launch environment.

Cargo computes the environment for the inputs it receives. Reconstructing
it from artifact messages or a value diff loses information about the
rustup proxy, forced cargo config environment entries and the association
between a build script's environment and its unit. Runtime libraries
remain live on disk, including libraries a program opens through plugins.

The embedded static launch helper has no ELF interpreter. The launched
program's dynamic loader handles `LD_PRELOAD`. The helper records arrival
and entry into the exec phase for a cargo-launched run, or writes the
environment record for a probe.

## Boundary

This is the role `make install`, `make bench` and friends play around a Rust
project, not make itself. Cargo owns the dependency graph. brokkr owns the
policy around it: locking, provenance, clean-tree rules, stamps, worktrees,
measurement. No general target graph where one step depends on another; once
`[bin]` grows that, brokkr is a worse make.

## Open questions

- Which config declares a program built at an old commit: that commit's, read
  leniently, or the current one. A script is versioned with its commit, which
  favors the commit's own actions; the declaration is the hard part.
- How features enter provenance and any key that groups runs by build (piners'
  schedule estimates key on profile alone).
- Whether to keep all install actions in the existing `[[install]]`
  steps or add an opt-in Lua action. A Lua action would need defined
  builtins, filesystem access and failure semantics.
- Migration of every existing `[bin]` and `install` use, under the config
  contract: no config that loads today may stop loading without approval.
