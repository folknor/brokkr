# Redesigning [bin] and install

Named programs and their launch policy are implemented. The inputs record
the use cases. The last section tracks the work still open.

## Why

Several tickets ask to declare a program's build and arguments together.
A reusable declaration gives callers the same build settings and leading
arguments for each invocation of a name.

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
  `run --commit` builds a target from that commit. A named run uses the
  current declaration with targets discovered in the selected worktrees.
- **Install-time actions.** brokkr itself needs `brokkr guard --install` and
  `brokkr-results-server deploy` after installing, and bz needs `bz deploy`.
  `[[install]]` now supports ordered copy and run steps, including
  post-install commands.
- **A program can live in a nested workspace** (brokkr#214), with `--with`
  still resolving against the root workspace. In a declaration, that is a
  manifest or workspace field per program. The two builds need to preserve
  their own working directories, cargo config chains and target directories.

## Implemented shape

A program entry is its own alias. The configuration is declarative
and help can list it without running Cargo. Only an explicit positional
name looks up a program. Bare `run` still uses `[bin] default` or the
ordinary Cargo fallback. A program can shadow a same-named bin in the live
workspace. The warning appears when the name resolves, and `--bin NAME`
selects a Cargo bin directly.

Cargo programs set `bin` and can set `args`, `profile` and `with`. The
profile falls back to the usual `[bin]` default. A contradictory
`--profile`, `--debug` or `--release` is refused before build or worktree
admission. Fixed `args` are prepended, and the first resulting argument
selects the per-subcommand table. The table can replace either setting.
For example, piners' named corpus run always selects its `run` settings.

```toml
[program.corpus]
bin = "corpus"
args = ["run"]

[program.corpus.command.run]
profile = "corpus"
with = ["corpus-harness"]
```

`brokkr run corpus --all` forwards `run --all`. A separate entry with the
same bin and without fixed args can choose subcommands from the CLI.
Elivagar's devkit uses that shape for `tilegen` and `ocean-build` with
`elivagar` as a peer. A subcommand can clear inherited peers with
`with = []`. A declared list owns the selection. Missing lists leave
`--with` available. Single peers retain the existing launcher and artifact
variables. Multiple peers get numbered pairs in declaration order and
share the invocation's peer build flags.

The declaration comes from the current config, including its includes, for
`--commit` and `--with-commit`. This follows the established `[bin]` model,
keeps options and help readable without entering a worktree, and allows
naming a target that only exists at an old commit. Each target is looked up
in its own build tree. The commit and extra features remain invocation
inputs. No config load requires Cargo metadata.

An argv `command` is the other program kind. It runs at the project root
under the lock and records its status in run history. See
`notes/run-commands.md` for the command decisions and script inventory.

A valid legacy hostname table called `program` keeps its meaning. The
ambiguous shape includes a lone `[program.tilegen]` table because the host
schema treats `tilegen` as opaque. To use that alias, choose a different
name or declare it alongside another program that disambiguates the table.

## Launching

The launch contract is in "How a program is launched" in
`docs/commands/run.md`. Named Cargo programs use the same build and
launch paths as their raw forms.

- Plain `run` and `run --commit` share a selection and environment between
  a captured build and a launching `cargo run` in `src/runnables.rs`.
  Runner preflight comes between them. brokkr reads any expected receipt
  after the launch returns an exit code.
- Script benches, `serve` and runs with peers use `BuildRecipe` and
  `ProbedRecipe` in `src/build.rs`. Each target gets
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

- How a program could select a nested workspace or package and declare
  build features or rustflags. Those fields are still proposals.
- How features enter provenance and any key that groups runs by build (piners'
  schedule estimates key on profile alone).
- Whether to keep all install actions in the existing `[[install]]`
  steps or add an opt-in Lua action. A Lua action would need defined
  builtins, filesystem access and failure semantics.
- Whether to extend declared programs to install or script-bench builds.
  Existing `[bin]` and install settings continue through their current paths.
