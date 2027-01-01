# Run, build and install

`brokkr run`, `brokkr build` and `brokkr install` launch, build and install a
workspace's own binaries. They work in any Rust project, aren't
project-gated, and need no `brokkr.toml`. `run` builds and runs one target;
`build` builds one and hands a script its path; `install` puts the project's
binaries on `PATH` and runs its post-install steps. Together they cover the
session loop that would otherwise reach for raw cargo. pbfhogg's
verification and dataset tools run through `run`; its benchmarks use
`brokkr bench NAME`.

None of them requires configuration. Targets come from `cargo metadata
--no-deps`, so every bin and executable example in the workspace can be run
by name as soon as it exists. The optional `[bin]` section sets defaults
(`brokkr man config bin`). A project can declare named programs under
`[program.NAME]`, including commands that need no Rust workspace
(`brokkr man config program`).

This page covers `run` and its features, how a program is launched, the
`--commit` and `--with` flags, named programs, target discovery, the bare form,
argument forwarding, stopping a run, `build`, `install`, the profile, the
lock and toolchain, unconfigured trees and exit statuses.

## run

`brokkr run` resolves `NAME` to a configured program or a discovered target.

```text
brokkr run [NAME] [--debug|--release|--profile NAME] [--features LIST]
           [--all-features] [--no-default-features] [--commit REF]
           [--with TARGET [--with-commit REF] [--with-features LIST]
            [--with-all-features] [--with-no-default-features]]
           [-- ARGS...]
brokkr run [OPTIONS] PROGRAM [ARGS...]
brokkr run [OPTIONS] --bin NAME [-- ARGS...]
```

For a Cargo target, brokkr runs this from the build root, the working directory.

```text
cargo run --quiet --config 'target.HOST.runner=[BROKKR-LAUNCH, "--plan", PLAN]'
  [--release|--profile NAME] -p PKG --bin|--example NAME
  [feature flags] [-- ARGS...]
```

The `--config` argument makes brokkr's launch helper the last hop (see How a
program is launched).

brokkr always names the target rather than leaving it to `-p`. Cargo bails
on a package with several bins instead of guessing, so naming the target
makes every resolution brokkr makes an explicit one.

brokkr captures the build's output. Before the run, it builds the same selection
with the output held back, announced by one `[build]` line and closed by a
`done in` line. The program gets the features its own package asks for.
If cargo config or the environment sets `resolver.feature-unification`,
brokkr passes `selected` on cargo's command line for the launch and for the
launch probe used by `serve`, stacks and script benches. Programs that call
cargo themselves keep their own resolver settings. brokkr keeps the
build in this checkout's Cargo directory inside the build store.
`cargo run` starts it from there (`brokkr man config build_budget`).
A failing build prints `cargo build failed` with Cargo's diagnostics and
exits 1, as under `--commit`. A successful build prints only the warnings
the quiet run wouldn't: build-script
`cargo::warning` lines and cargo's own, such as an unused `[patch]`. brokkr
leaves compiler warnings to the run, which replays a local crate's warnings
from cargo's cache, so each prints once.

Before the captured build, brokkr evaluates `[cargo_env]` once for the
target and checks the runner using that environment. The build and the run both
reuse the evaluated values and removals.

The run then finds every unit fresh and compiles nothing, as a rule. Cargo
revalidates its inputs, so a file saved during the build makes it rebuild,
and that rebuild prints cargo's quiet output, uncaptured.

When the launch returns an exit code, `run` reads any expected receipt
before printing `[run] NAME finished after X (exit CODE)`.
See How a program is launched for receipt failures. On the plain path and
under `--commit`, the time covers the quiet `cargo run`, including its
freshness check and any rebuild that check starts. Under `--with` the time
covers the program alone.

A stop accepted once the run is launched prints `[run] NAME interrupted`.
A stop accepted during the build prints no `[run]` line, and brokkr reports
a signal death as an error instead.

brokkr's own output stays off stdout. Every line brokkr prints for `run`,
the lock wait, the build, the target index and the runtime, goes to stderr.
`brokkr run NAME > out.json` holds only what the program, or a configured
runner, wrote. This holds under `--commit` and `--with` too.

The target resolves in this order, first match wins:

1. An explicit `--bin NAME` or a configured program named by the positional `NAME`
2. A Cargo bin or executable example named by the positional `NAME`
3. The Cargo target named by `[bin] default`
4. The workspace's sole runnable
5. An index (see Bare form)

A name that matches nothing is an error that says so. It says `([bin]
default)` when the name came from config rather than the command line, since
a stale default otherwise looks like a typo. A name that matches several
targets is an error too, listing them. brokkr doesn't guess between two
targets that share a name; the fix belongs in `Cargo.toml`.

A non-zero exit from the program becomes brokkr's own exit code, with no
`[error]` line, since the program already said what it had to say. On every
path:

- A failed captured build exits 1 after its diagnostics.
- A rebuild that the launching `cargo run` itself fails passes cargo's code
  through, as the program's would be.
- A helper failure during a cargo-launched run makes brokkr exit 1.
- A failed probe makes `run --with` exit 1 before either program runs.
- brokkr reports a target killed by a signal that didn't come from brokkr's
  stop, and exits 1. On Unix cargo execs the launch helper in its own place
  and the helper execs the program, or a configured runner, so brokkr sees
  the signal death itself.
- An accepted interrupt or graceful stop exits 130.

A failing `cargo install` ends with cargo's diagnostics and a one-line
`[error]` naming the package, and exits 1.

brokkr prints a refusal about the request rather than the build bare,
without a `build:` or `config:` prefix. These are such refusals:

- no such target
- a name shared by several targets
- no bin targets to install
- a `[bin] install` entry with no bin

## Features

brokkr forwards `--features` (short `-F`), `--all-features` and
`--no-default-features` to cargo verbatim. Each `--features` value reaches
cargo as its own `--features` argument, unchanged and in order, on every
path that builds: plain `run`, `--commit`, `--with`'s own flags and `brokkr
build`. brokkr doesn't resolve or validate feature names against the
workspace. Cargo owns that grammar, comma- or space-separated with
`--features` repeatable, and a typo should fail with cargo's own message
rather than be silently dropped. You can invoke a feature-gated instrument,
such as `--features opcode-counts` or a bench built with an extra probe,
without raw cargo.

`--all-features` and `--features` conflict, and clap rejects the pair:
asking for everything and asking for a list are different questions.

There is deliberately no `[bin]` feature default. A per-target default would
change what bare `brokkr run NAME` builds without saying so, which is how a
keep-or-revert measurement gets corrupted: the flag has to be visible in the
invocation that produced the number. A named program can declare its own
features, which brokkr prints when you run it (see Programs).

The feature flags belong to `run` and `build`. `install` ships the project's
binaries as configured and has no feature surface (see Locked by default).

## How a program is launched

brokkr either lets cargo launch the program or records the environment
cargo computes for a direct launch. Plain `run` and `run --commit` let
cargo launch the program with its full setup:

- a configured runner
- the dynamic library search path
- cargo config `[env]`
- the `CARGO_*` runtime variables and build-script `rustc-env` values
- the variables the rustup proxy adds, and a jobserver cargo inherited

brokkr reconstructs none of it. It passes cargo its own runner for the
host, `brokkr-launch`, and cargo executes that in the program's place, with
the program's launch environment. The helper changes to the directory the
program runs in, executes your runner if one applies and then the program,
under the same process ID. So signals, process groups and the PID that
`brokkr lock` reports all reach the program, or your runner, as they would
under `cargo run`.

For these launches, the helper forwards inherited environment entries byte
for byte, in order.

The helper is a small static executable with no ELF interpreter, so an
`LD_PRELOAD` or library path in the program's launch environment can't run
inside it. brokkr carries it built in and writes it to
`~/.brokkr/launch/helper/DIGEST/brokkr-launch` on first use. When brokkr
looks up the helper in a writable cache, it removes partial copies left by
interrupted writes.

The helper exists only for 64-bit little-endian Linux on x86_64 or aarch64.
Built for any other target, brokkr refuses the launches that need it. Its
build uses the linker configured for the target, as Cargo's
`target.TRIPLE.linker`, but no rustflags or compiler wrapper, and fails the
brokkr build if the result is not a static executable for the target. It
needs `/proc/self/exe` readable when it runs.

The helper isn't a Cargo target, so under `cargo clippy` brokkr's build
script lints its source itself, with the `[lints.clippy]` table of brokkr's
`Cargo.toml` and the lint-level flags given after `--`, and fails on any
finding. No other flag after `--` reaches it, and `[lints] allow_exact`
doesn't apply to it.

A runner with no `/` in its name is searched on `PATH` as glibc's `execvp`
searches, whichever libc your cargo uses: `/bin:/usr/bin` when `PATH` is
unset, an empty entry meaning the bare name, and a file with no `#!` line
run with `/bin/sh`. When the program runs in another directory than cargo's,
a relative entry is taken against cargo's directory.

brokkr puts each launch's plan and receipt under `~/.brokkr/launch/plans/`,
outside the source and target trees, and removes both when the launch ends.
The helper records arrival after identifying its mode and plan path. The
receipt records entry into the exec phase and any setup or exec failure.
The helper also reports failures over a local socket when it can. That
report takes precedence over the receipt. A configured runner decides
whether to execute the target.

If cargo exits 101 with an expected receipt missing, brokkr reports the
missing receipt and passes through 101, the code cargo uses for a failed
rebuild. A program cargo ran in place of the helper could also exit 101.
The helper itself can fail before it writes a receipt.

For every other exit code, a missing expected receipt is an error. An
unreadable receipt, a malformed receipt or a receipt showing only arrival
is also an error. brokkr reports these errors before any runtime summary.

brokkr's runner is a `--config` value, cargo's highest config layer, and
cargo never merges runner values: a higher layer replaces a lower one. So
it replaces your own runner for the host from a cargo config file, and
cargo prefers it over every `cfg()` runner. brokkr then resolves your
runner, exact-target or `cfg()`, as cargo would, and the helper runs it:

- the highest config layer's value wins
- a string splits on whitespace
- a program path is relative to the project of the file that set it
- a bare name is found on the `PATH` of the program's launch environment

The `cfg()` selectors are matched against what the compiler cargo uses
reports for the host. brokkr asks it as cargo does: with the build's
rustflags, through any configured rustc wrappers, and with cargo config
`[env]` applied. It asks only when a `cfg()` runner exists.

For plain `run` and `run --commit`, brokkr checks the runner override
before the captured build. Cargo reads its configuration again when it
launches. These configurations would defeat the override or make cargo
refuse:

- `CARGO_TARGET_TRIPLE_RUNNER` set for the host
- `target-applies-to-host` in a cargo config file
- a configured build target (`build.target`, `CARGO_BUILD_TARGET`)
- a runner whose config layers mix a string and a list, which cargo can't
  merge
- two `cfg()` runners that match the host, which cargo refuses itself
- a `cfg()` selector brokkr can't evaluate, or a `cfg()` runner when the
  build's rustflags can't be read or are themselves chosen by a `cfg()`
  selector

With one of them, plain `run` says so and launches with plain `cargo run`,
which still gives the program cargo's full launch setup. `run --commit`
refuses, naming the configuration.

`run --with`, script benches and `serve` launch snapshots directly. brokkr
checks the runner override before building a target for a launch probe.
After building, it asks `cargo run` to invoke the helper in probe mode. The
probe uses the build's directory, selection and environment, including the
values already computed by `[cargo_env]`. The helper opens the executable and
records its device, inode and SHA-256 digest. It writes that receipt with the
executable path, working directory and environment entries under
`~/.brokkr/launch/probes/`, then exits. brokkr removes the record after use.

If Cargo succeeds but brokkr refuses the probe, brokkr prints warnings from
Cargo and its build scripts. brokkr suppresses warning replay for an
accepted probe.

A direct launch uses a map of `KEY=VALUE` assignments. The first `=`
separates the nonempty key from the value, which may be empty. Both retain
their original bytes. brokkr refuses a probe with a malformed assignment or
a repeated key. A saved `serve` environment follows the same assignment
rules and stores the composed server environment separately from its cwd
and executable.

A direct launch refuses if cargo selects a runner or if brokkr can't prove
its probe override applies. A build that injects rustflags through
`--config` can refuse if a configured `cfg()` runner needs those flags
to resolve. It also refuses if the record is missing,
any compiler artifact reports a value other than `fresh: true`, or the
recorded executable differs from the build's file or the snapshot's bytes.
After the helper exits, brokkr compares the recorded device and inode with
the open build file. It compares the recorded digest with the open snapshot's
SHA-256 digest.

The program starts with the recorded environment. brokkr replaces
`MAKEFLAGS`, `MFLAGS` and `CARGO_MAKEFLAGS` with its own live values where
present. Each explicit launch addition wins for its key, including an
addition that sets the library search path. Under a hold, the program then
gets its own launch cohort (`BROKKR_EXEC`) and the hold's capability at its
spawn, as any child brokkr starts does, over the recorded values and a
Cargo `[env]` override of them. The build and its probe share one cohort,
since a crate that reads it would otherwise see a changed input and the
probe would find the build stale. The snapshot stores only the executable.
Runtime libraries remain in cargo's output directories, except for `serve`,
which copies them (`brokkr man serve starting-a-serve`).

## --commit

`--commit REF` runs an older build of a target, so you can A/B two builds of
the same target:

```sh
brokkr run --commit a5cc1f8 bench -- --preset mtf --repeat 3
brokkr run bench -- --preset mtf --repeat 3
```

`--commit REF` builds the target in a persistent worktree of `REF`, the one
`crit` and `brokkr bench` use. `worktree_keep` sets how many brokkr
retains, least recently used first out, and `brokkr clean --worktrees`
removes them. brokkr then runs the binary from the directory you invoked
`brokkr run` in.

When you invoke brokkr in a subdirectory of the repository, the build uses
the same subdirectory of the worktree. brokkr refuses a commit that has no
such directory.

Worktrees live in `~/.brokkr/worktrees/CHECKOUT_KEY/SLOT_ID/`. New slots use
the full commit ID. For new and reused checkouts, including abbreviated
slots, brokkr checks that the checkout links to your repository and that
HEAD matches the full commit ID before and after checking the files. If Git
cannot read a candidate checkout's HEAD, brokkr stops before replacing the
checkout or enforcing retention. Each slot holds the checkout and a symlink
for each sibling named by a relative path dependency in the commit's
manifests. For example, `../pbfhogg` resolves to the live sibling.
Absolute paths keep their authored destinations. brokkr refuses a
relative dependency that climbs more than one level outside the checkout.
If an entry blocks a sibling link or points to a different location,
move the entry out of the slot and rerun. Cargo config path overrides are
outside the manifest scan.

Worktrees share a pre-existing directory because a sandboxed agent needs
that directory in its writable roots before it can create a slot there.
Their isolated target dirs live under the project's own effective target
dir (`TARGET/brokkr-worktrees/...`), so a worktree build writes to the same
disk as any other build using that target root. Brokkr checks the slot
parent and Git's registration directory before a cut. It checks capacity
again where slot setup creates the target directory or adds links, and
checks the Cargo recipe's destinations before compilation. See
`brokkr man clean` for the disk gate. If a reused slot's target link points
outside the current target root, brokkr refuses reuse.
Remove the link to let brokkr recreate it under the current root.

Builds use that constructed path directly, not the link. A brokkr command
run from inside a slot's checkout checks the link the same way, against the
target root of the checkout that cut the slot. Brokkr finds that checkout
from Git: the slot's registration must point back at it and the slot's key
must be its own. A slot cut from a linked Git worktree, a subdirectory of a
repository, or a checkout with a separate Git directory can't be traced
that way, so commands run inside it refuse. Running `--commit` from the
original checkout still works. You can't run `--commit` from inside a slot.

If the target root's path contains braces, brokkr pins only the target dir
and leaves the intermediate build dir to Cargo, as for any other tree. If
the resolved path isn't UTF-8, commands that read Cargo's JSON metadata
refuse.

For a historical build, brokkr uses the worktree's target directory for
both final artifacts and intermediate files. This applies to `build`,
`run` and a historical arm selected with `run --with-commit`. The
directory stays with the slot across invocations. See
`brokkr man config worktree_keep` for cache reuse and Cargo's path limits.

The split between the two trees is the point. The build happens in the
worktree, so the commit's own manifests, tracked lockfile and `.cargo`
config decide what is compiled. The program runs in the live tree, so
relative paths in its arguments, and any cache or data it reads relative to
its working directory, resolve against the same directory as the plain
`run` it is compared against. A historical build uses the configuration
resolved at startup: the user-wide layer, the live `brokkr.toml` and its
includes. brokkr never loads the commit's `brokkr.toml`, so one this brokkr
would reject doesn't block the build. The live `[cargo_env]` entries are
evaluated in the worktree, where an entry the old checkout can't satisfy
still fails. That doesn't guarantee identical inputs. A
default can change between the two builds, and a path the build embeds, one
rooted on `CARGO_MANIFEST_DIR`, points into the worktree. A program that
asks git about its working directory sees the live checkout, not `REF`.

brokkr lets Git Large File Storage (Git LFS) finish the checkout with
pointer files when a download fails. Skipped smudging and committed
pointer files can also leave pointer text on disk. When brokkr finds
pointer text in a new or reused worktree, it warns with the checkout path,
the file count and a short sample of paths. The sample escapes non-UTF-8
path bytes as hexadecimal.

brokkr seeds an untracked lockfile from the live tree's. When the commit
doesn't track its root `Cargo.lock`, as in a project that gitignores it,
every admission of the worktree, cut or reused, copies the live tree's
`Cargo.lock` over the checkout's, read at that moment. Without the seed the
worktree would build against whatever cargo resolved the day the slot was
cut, and a `--commit` arm would differ from the live one in dependency
versions as well as code. Cargo may still amend each copy to fit the
commit's manifests: the seed equalizes the starting bytes, not the
resolution. brokkr reports a seeded build that fails as it is, never retried
unseeded.

brokkr never seeds a lockfile the commit tracks. Every run starts from the
committed one: if Cargo amends it to fit the commit's manifests, brokkr puts
it back after the run and warns (`brokkr man config worktree_keep`).

With no live lock, the worktree keeps the untracked one it holds, or cargo
resolves afresh. brokkr manages only the conventional layout, where each
side's root `Cargo.toml` is its own workspace root: a `[workspace]` table,
or a `[package]` naming no other workspace, with no directory above it
declaring one. If brokkr can't read or parse an ancestor manifest, it
leaves lockfile resolution to Cargo. Reuse allows an untracked lockfile in
the root or the build directory. Automatic retention still counts it as a
change when Git reports it. It doesn't detect a `resolver.lockfile-path`
override. The run log says which case applied, and a script bench stores
it, with the file's digest after the build for a regular lockfile in a
managed layout (`brokkr man results`). A crit baseline's stamp records the
digest of the workspace root's lockfile after the run, whatever its source
(`brokkr man crit`).

Without `--commit` you would hand-roll the A/B with a second
`CARGO_TARGET_DIR` or a tarball of the old source, and those leftovers pile
up in the tree, unknown to `clean`.

For `run --commit` without `--with`, the captured build and the launching
`cargo run` both run in the worktree. The commit's cargo config shapes the
launch too. The
launch helper then changes to the live tree before it executes the program.
The flags mean the same as on the plain path: the profile, `--features`,
`--all-features`, `--no-default-features` and the target name all apply.
brokkr discovers targets in the worktree, since the commit may predate a
target or have one the live tree dropped.

For direct launches and `brokkr build`, brokkr matches the package ID from
discovery and the target's exact kind and name against cargo's artifact
records. Exactly one record has to match. Several `build.target`s or an
artifact dependency on the same target can produce multiple matches.
Cargo's records lack a field identifying which units it built as roots.
Plain `run` and `--commit` use the executable the launching `cargo run`
selects.

## --with

`--with TARGET` hands the program another target's path, for a program that
drives another workspace binary as a subprocess, such as a verifier against
the build under test:

```sh
brokkr run --with pbfhogg pbfhogg-verify -- all denmark
brokkr run --with pbfhogg --with-commit a5cc1f8 \
    --with-features zlib-ng pbfhogg-verify -- all denmark
```

`--with TARGET` builds and snapshots `TARGET` as `brokkr build TARGET` does.
brokkr holds the lock across both builds, both probes and the run. The
program receives two absolute paths:

- `BROKKR_WITH_EXE` names a launcher that executes the peer snapshot with
  its recorded environment.
- `BROKKR_WITH_ARTIFACT` names the raw peer snapshot, for inspecting its
  bytes or launching it with an environment you supply yourself.

It also receives how the peer was built (see How the peer was built).

The peer launcher forwards its arguments and keeps the caller's working
directory. It starts from the peer's recorded environment and applies what
its caller changed relative to the environment brokkr started the outer
program with:

- A variable the caller added, or set to a value other than its starting
  one, reaches the peer with the caller's value.
- A starting variable the caller removed is absent for the peer.
- A variable the caller left as it started has the peer's recorded value,
  or is absent if the peer's record lacks it. So the outer program's own
  values for its cargo variables, library search path and the
  `BROKKR_WITH_` variables brokkr set reach the peer only where the caller
  changed them.

A variable the caller set to exactly its starting value reads as
untouched. Removing a variable only the peer's record holds is not
expressible: launch `BROKKR_WITH_ARTIFACT` with an environment of your own
for that. The peer launcher skips malformed caller entries and uses the
first assignment for each key, as a lookup in the caller would.

Two kinds of variable are exempt from the merge. `MAKEFLAGS`, `MFLAGS` and
`CARGO_MAKEFLAGS` are the caller's live values, or absent. The variables
that tie a process to a hold, a run, a sidecar, a harness artefact
directory, a serve generation (`BROKKR_SERVE`) or a stack operation
(`BROKKR_STACK_OP`) always have the peer's
recorded value, or are absent, whatever the caller passes, so the peer's
cohort is its probe's, not the outer program's. The launcher is
available for the lifetime of the run.

The program's own flags keep applying to the program: `--commit`,
`--features`, `--all-features` and `--no-default-features` choose what the
program is built from. The `--with` target has its own flags, each refused
without `--with`:

- `--with-commit REF`
- `--with-features LIST`, repeatable
- `--with-all-features`
- `--with-no-default-features`

The profile is shared. One `--debug`, `--release` or `--profile`, or the
`[bin]` default, builds both. A named program uses its effective profile
for both (see "Programs"). brokkr builds the peer first and the outer
program second. It then probes the peer and the outer program in that
order. Any worktree stays active through its probe.

brokkr launches the outer snapshot from the directory where you invoked
`brokkr run`. It adds the peer variables only to that launch. Values for
those names that you already exported, numbered ones included, remain
ordinary build inputs. brokkr removes them from the environment the program
starts with and from the peer's recorded one, so a variable brokkr didn't
set is absent.

### How the peer was built

These variables tell the program how brokkr built the peer:

- **`BROKKR_WITH_PROFILE`**: the name of the selected cargo profile, such as
  `dev`, `release` or a custom profile's name.
- **`BROKKR_WITH_COMMIT`**: the full commit ID at HEAD of the checkout the
  peer was built in. Under `--with-commit` that is the worktree's.
- **`BROKKR_WITH_DIRTY`**: `1` if that checkout had changes, else `0`.
- **`BROKKR_WITH_FEATURES`**: the features cargo resolved for the peer's own
  target, comma-separated. It is empty when there are none.
- **`BROKKR_WITH_FEATURE_FLAGS`**: the feature flags brokkr passed to cargo,
  separated by spaces. It is empty when there were none.

They describe the build this invocation ran, including one where cargo
reused an executable it had built earlier.

brokkr samples the commit and the changes once per peer, under the lock and
before that peer's build starts. The checkout is the one containing the
build's directory. Changes count as they do for `install` (see Build stamp),
so prose, config files and untracked files count. An untracked `Cargo.lock`
in a `--with-commit` worktree counts too, unless Git ignores it. If brokkr
can't confirm that a change is its own edit, it counts.

An absent variable means brokkr doesn't know:

- The commit and the changes are both absent outside a Git checkout, before
  its first commit, when Git can't read HEAD and when HEAD differs before
  and after brokkr reads the changes.
- Only `BROKKR_WITH_DIRTY` is absent when Git fails to report the changes.
- Either feature variable is absent when its text is over 16,384 bytes.

A failed sample doesn't stop the run. brokkr writes the reason to the run
log when one is open. A program that needs a clean commit has to check for
`BROKKR_WITH_COMMIT` and for `BROKKR_WITH_DIRTY=0` itself.

The sample has the limits the build stamp's has (see Build stamp). It
doesn't see an edit made while the peer builds. The feature variables don't
identify the executable. A request such as `dep/feat` can change it without
changing `BROKKR_WITH_FEATURES`, and neither variable has the features cargo
resolved for the dependencies.

## Programs

Declare `[program.NAME]` to give a run its own name. The name picks the
program and its fixed leading arguments. `brokkr run --help` lists the
configured programs. The fields and examples are in
`brokkr man config program`.

Put brokkr options before the name. Every token after the name reaches the
program verbatim, including `--help`, `--` and empty arguments. The
configured `args` come before that tail. When a program shadows a bin in
the live workspace, brokkr warns as it resolves the name.
`brokkr run --bin NAME -- ARGS...` selects the Cargo bin directly.

A Cargo program owns its effective profile. `--debug`, `--release` and
`--profile NAME` may confirm that profile. A different selection is refused
before any build. The first argument, including any fixed leading argument,
selects a `command.SUB` table if one matches. Each field in that table
replaces the corresponding program setting. An omitted profile uses the
program setting or the usual `[bin]` default.

The program's `features` and `rustflags` apply only to its own Cargo build.
Peers keep their own settings. brokkr prints the combined feature list and
extra rustc tokens when the program supplies either list.

- `--features` adds to the program's list, in command-line order.
  `--no-default-features` disables Cargo defaults and keeps explicit
  features. brokkr refuses `--all-features` with a nonempty program list.
- `rustflags` appends to the flags Cargo would use in the build tree.
  For example, a final `-Ctarget-cpu=x86-64-v3` overrides an earlier
  `-Ctarget-cpu=native`. brokkr keeps the usual target directory, including
  worktree isolation for `--commit`. Cargo tracks flag changes there.
  If brokkr can't determine the winning list, for example when a target
  selector is ambiguous, it refuses the build.

A declared `with` list owns the peer selection. An explicit
`--with TARGET` must match the declared single peer. An empty list clears
inherited peers and refuses `--with`. With no list at either level, the
invocation may supply `--with`. A single peer uses the environment
variables in "--with". With multiple peers, every one of those names has a
suffix: `BROKKR_WITH_EXE_1`, `BROKKR_WITH_COMMIT_1` and the rest describe
the first peer, then `_2` and so on in list order. Each peer uses the
effective program profile and the same `--with-commit` and peer feature
flags.

Cargo programs accept the usual `--commit` and feature flags. The current
project config declares the program even for historical builds. brokkr
discovers each selected Cargo target in the tree where it will build it.

### Project commands

A program with a `command` argv list starts the executable directly under
the global lock. A bare executable name is searched on `PATH`. The
working directory is the project root holding `brokkr.toml`. Relative
executable, script, input and output paths are relative to that directory.
brokkr appends configured `args`, then the invocation's arguments, to the
command's argv.

Cargo build options are refused for command entries, including `--commit`,
`--with-commit` and `--with`. Child output goes to the inherited streams.
The run log records the invocation and completion and history records the
exit code. See "Stopping a run" for process-group cleanup. `run` holds the
lock until the command exits; `brokkr serve NAME` starts a long-running
command in the background instead (`brokkr man serve`).

## Target discovery

`cargo metadata --format-version 1 --no-deps` yields every workspace member,
and brokkr keeps each package's `bin` targets and its executable `example`
targets. An example whose `crate-type` names anything but `bin` is a
library example. It has no executable, so it is never listed, never the
sole runnable and never a rival for a shared name. brokkr refuses naming
it, or making it `[bin] default`, before anything builds.

The identifier is the target name, cargo's `--bin` and `--example`
namespace, not the package name. The two coincide often enough to confuse
when they don't.

`install` sees only the `bin` targets: an example is a thing you run, not a
thing you ship.

## Bare form

Bare `brokkr run` with several candidates and no `[bin] default` prints an
index and exits 0, the bare-is-an-index shape `sync`, `service` and `man`
share. Not knowing which target you meant is a question, not a failure:

```text
[run]     4 runnable targets:
            app (bin)
            migrate (bin, app)
            bench (example, app-core)
            replay (example, app-core)
          run one with `brokkr run <name>`, or set [bin] default
```

The index shows the owning package only when it differs from the target
name, since `app (bin, app)` says nothing twice. With exactly one runnable
in the workspace, the bare form runs it: an index of one would prompt you
to type the only possible name.

## Forwarding arguments

`brokkr run NAME -- ARGS...` forwards everything after `--` to the program,
after cargo's own `--`.

The bare form with arguments, `brokkr run -- --variations 64`, forwards
everything after the `--` too. A `--` reached before any `NAME` leaves
`NAME` empty, so `run` falls back to `[bin] default` or the sole runnable.
Only the first `--` is brokkr's and any later one is the program's, so
`brokkr run -- -- --help` forwards `-- --help`. Flags before the `--`, with
their values, parse as usual (`brokkr run --features a,b -- --help`).

## Stopping a run

`brokkr kill` asks the lock holder to stop with SIGTERM, and cancels that
project's queued commands first. It acts in the holder's own project, or in
another with `--project NAME` or `--all` (`brokkr man hygiene`).

During a Cargo-backed `run`, brokkr forwards SIGTERM to its direct child
and waits up to 1.5 seconds for that child to exit before sending it
SIGKILL.

- With `--with`, the child is the outer snapshot. A SIGTERM handler in
  that program has the grace period to shut down and print its summary.
  If the outer program starts the peer, the peer launcher replaces itself
  with the peer under the same PID.
- Plain `run` and `run --commit` launch `cargo run`, which on Unix execs the
  launch helper in its own place, and the helper execs the program, or your
  runner, in turn. The signal reaches that process. A runner must forward it
  for the program beneath to see it.

A stop observed by the last check before the spawn launches nothing; one
that arrives after it is delivered to the launched child. Cargo-backed run
children inherit brokkr's process group. Their own descendants depend on
their parent to forward the stop.

Configured project commands run in their own process group. On a stop,
brokkr sends SIGTERM to that group and allows up to 1.5 seconds for the
leader to finish. brokkr sends SIGKILL to remaining group members when the
leader exits or the grace expires. Group members also stop when the
leader exits normally. Commands that need input can read it from a pipe
or redirected file.

For `brokkr bench`, including children of `preflight()` and
`validate_built()`, the same stop sends SIGTERM to the child's process group
and waits up to 1.5 seconds for the group leader to exit. As soon as the
leader exits, or the grace expires, brokkr sends SIGKILL to the group to
stop the remaining members. This interruption grace is separate from a
bench's `stop_at` marker grace and wall deadline. `brokkr kill --hard` skips
the grace and cleanup and sends SIGKILL to brokkr and its descendants.

brokkr stops a server started by `brokkr serve` differently. Once its start
has returned it holds no lock, so `kill` doesn't stop it, and lists the
project's live serves as left running. `brokkr serve --stop` sends its
process group SIGTERM, waits the serve's grace (5 seconds unless `--grace`
set another at the start), then sends the group SIGKILL. See `brokkr man
serve`.

## build

`brokkr build` builds one target and prints a path to a snapshot of it. It
takes these options:

```text
brokkr build [NAME] [--debug|--release|--profile NAME] [--features LIST]
             [--all-features] [--no-default-features] [--commit REF] [--to DIR]
```

Use it from a script that runs a workspace binary itself, such as a
differential test or a comparison against another implementation, and so
needs its path rather than a `brokkr run`. A script that runs `cargo build`
on its own is foreign to the host. The rustc guard refuses its compiles
while a hold exists. Before building, brokkr reaps a cargo holding a lock
in the selected checkout's build directories (`brokkr man hygiene strays`).
A script that runs a program from the target directory without building gets
whatever the last build of anything sharing that path left there, possibly
another commit's or another feature set's. brokkr doesn't write to
`target/PROFILE/`, so a program there isn't from brokkr at all.

`build` resolves `NAME` to a Cargo target (see Target discovery). It
builds the target under the lock, from the live tree or a `--commit`
worktree, and copies the executable to this path under the project root:

```text
.brokkr/artifacts/XXH128/NAME
```

On success, stdout contains the absolute path's filesystem bytes followed by
one line feed. Read through end of file and remove exactly the final byte if
the path may end with a line feed. For ordinary paths,
`bin=$(brokkr build dellingr --release)` captures the path. Lock waits,
build progress and errors go to stderr.

`--help` prints to stdout before anything else runs. A `NAME` that doesn't
pick exactly one target fails after printing the same index `run` prints.
It writes no path to stdout.

brokkr publishes the snapshot under the same lock it holds for the build.
It hashes the copy to choose its directory. A later build
reuses a regular file there if its digest and permissions match. If the
cache contains a changed file or a symlink, brokkr replaces the entry.
The file keeps its name, so you get the executable in another directory.
A program that finds siblings or resources beside its own path
(`current_exe`), or loads libraries through an `$ORIGIN`-relative path, sees
the snapshot directory instead of `target/PROFILE/`. Like running the
uplifted file directly, it gets none of cargo's launch environment.

brokkr keeps a snapshot for 24 hours after it last handed out its path. After
that, the next brokkr command that takes the lock in the project deletes it,
unless a process that you can inspect runs it or has its path in its arguments.
If brokkr can't list the processes in `/proc`, it keeps all snapshots for
that pass. If it can't inspect one snapshot, it skips that snapshot and
checks the rest.

Building the same program again counts as handing it out. `brokkr clean` keeps to
this too, since a script may be using a snapshot that you don't know of. In a tree
without a `brokkr.toml` you can delete `.brokkr/artifacts/` yourself: it holds
nothing else.

If you need a program for longer, or beside other files, use `--to DIR`.
brokkr then copies the executable into `DIR` under its own name, prints the
copy's path instead, and never deletes the copy. It makes `DIR` if need be and
replaces a file of that name.

### Reuse checks

Cargo decides that a unit needs no compile by comparing the modification
times of its inputs with the time of the build that produced it. A file
whose bytes change while its time doesn't move past that build, through a
copy or sync that keeps times, a restore or clock skew, leaves cargo handing
back the old executable. The `done in` line says `compiled` or `cargo
reused it`, from cargo's own record for the unit.

`build`, `run --with`, `serve`, a stack's once steps and a script bench's
build check that reuse against a ledger in `.brokkr/build-ledger/`, since each
launches or hands out a snapshot of the executable. After a compile, brokkr
records the inputs cargo's dep-info (`PROFILE/NAME.d` in the build store)
lists for the executable, with a digest of each regular file that holds the
same bytes before cargo starts and after it finishes. A directory, an
unreadable path, a file that changed during the compile and an input the
earlier dep-info did not list are recorded without one. The first compile of a
recipe therefore records no digests, and the second can. Only a unit cargo's
record says it compiled is recorded. A reuse whose executable bytes,
executable file and input list all match the record rehashes every recorded
file, and any one that differs from what was recorded fails the command,
naming the files, before the path is handed out. An executable file that a
later compile replaced, even with the same bytes, leaves the reuse unverified
rather than refused. The line after `done in` reports how many inputs matched
and how many weren't checked, or why no record applied.

The check sees only what the dep-info lists, and only through the files it
could hash. It doesn't cover the environment, reads a build script or
procedural macro makes without declaring them, or what rustc read between
the two observations, and a recipe that differs only in inherited
environment shares its record. `run` without `--with` and `install` hand
off what cargo publishes itself, so they aren't checked.

## install

`brokkr install` installs the project's binaries with `cargo install`, stamps
them and runs the project's post-install steps. It takes these options:

```text
brokkr install [--debug|--release|--profile NAME] [--unlocked]
brokkr install --names
brokkr install --preview [--commit ID] [--json]
```

For each selected package, in install order (the `[bin] install` names as
listed, then the `install_paths` packages by directory), brokkr announces and
runs:

```text
cargo install [--debug|--profile NAME] --locked --path PKG_DIR
  --root CARGO_HOME
```

brokkr builds the package's bins first, in its build store, and `cargo
install` finds them there. It then stamps the bins each one installed (see
Build stamp) and runs the project's `[[install]]` steps (see Post-install
steps). `cargo install --path` installs every bin the package has, so the
selection is by package, not by target.

In brokkr's checkout, `brokkr install` installs `brokkr-cargo` first.
Without a matching front end it uses plain Cargo for that package, with
`--locked` and the release profile. The separate-workspace option
`[bin] bootstrap_cargo_front = true` always uses that bootstrap.

The final step adds a hard link to the stamped front end under a name
with a compatibility ID. Each successful install can remove retired
links after 30 days, even while commands wait in the queue. If a matching
link has expired, brokkr tries the plain name and checks the plan format.
Cargo tracks only the plain name. If you set Cargo's
`install.root`, set `CARGO_INSTALL_ROOT` to the same directory so the
step can locate the new program.

Both the front end bootstrap and the self-install below use fresh Cargo
output directories under the package's `.brokkr/`. Allow space for a
cold release build. An interruption can leave a `bootstrap-*` directory.

If the installed brokkr rejects a new config key, run `brokkr install` in
brokkr's checkout root as usual. Brokkr checks the project name and both
package manifests, then queues for the global lock. It runs a release
`cargo install --locked --path .` under the usual stray and compiler
guards. If Cargo config sets `install.root`, set `CARGO_INSTALL_ROOT` so
brokkr can locate the replacement.

Brokkr releases the lock before the replacement runs `install` with your
original options, including the usual build stamps. If the build fails
or the replacement still rejects the config, the command reports the
error and stops. Other projects and `install --names` keep the config error.

Before the first package installs, brokkr checks capacity for Cargo's
ledger and bin directory under the default root or `CARGO_INSTALL_ROOT`.
Brokkr warns when Cargo config selects the publication root. See
`brokkr man clean` for the disk gate.

Each `cargo install` runs with `--color=never --message-format=json` and
its output captured, as `run`'s build is. A `[build]` line announces it and
a `done in` line closes it. A failure prints `cargo install failed for
PACKAGE` with Cargo's diagnostics and exits 1. A success prints the compiler
warnings, build-script `cargo::warning` lines and cargo's own warnings,
a `PATH` hint among them,
and nothing of cargo's progress.

A project whose composed config has `[bin] install_enabled = false` is
refused before the lock is taken, so nothing builds and no `[[install]]`
step runs, whether its packages are
named or left to the sole-bin fallback, and no profile flag overrides it.
`install --names` then prints nothing and exits 0. `check`, `build`, `run`,
`serve` and `stack` are unaffected.

### Build stamp

Every bin `install` installs has the commit it was built from in it, so you
can detect a stale install from the file itself, without running it:

```sh
objcopy --dump-section .brokkr.build_info=OUT BIN /dev/null
```

`OUT` holds one line, `sha FULL_COMMIT_ID clean Y_OR_N`, followed by a
newline. The commit has 40 or 64 hex digits, and the clean flag is `y` or
`n`. `readelf -p .brokkr.build_info BIN` shows the line too. A file without
this section has no recorded commit. brokkr's own readers also accept a stamp
without the final newline.

A script reading the stamp should know two `objcopy` traps:

- `objcopy` reports a missing section on stderr with exit status 0, so test
  whether `OUT` was written rather than the exit status.
- Dumping to `/dev/stdout` truncates a stdout that is a file.

The last argument is where `objcopy` writes a copy of `BIN`. `/dev/null`
discards it, and leaving it out rewrites `BIN` in place.

Nothing in the build changes. After cargo installs the file, brokkr adds the
section with `objcopy --add-section`. The work happens in a private stage
directory brokkr creates inside `ROOT/bin`, named `.brokkr-stamp-` and a
random token, and marked as brokkr's. A copy of the installed file goes in,
`objcopy` writes the stamped copy beside it there, and brokkr reads the
copy's stamp itself and checks the exact bytes. The stamped copy gets the
original's permission bits, is synced, and is renamed over the original
only if that name still holds the file brokkr checked and `ROOT/bin` still
leads to the same directory. Then brokkr tries to remove the stage, and
warns if it can't. The section isn't loaded at run time. The project needs
`objcopy` (binutils) on `PATH`.

The stamped file is a new file, as Cargo's own copy is. It keeps the
permission bits. An owner, ACL or extended attribute set on Cargo's file by
hand isn't carried over, and nor are file capabilities or extra hard links.
It inherits `bin`'s default ACL, so it matches Cargo's file as long as that
default wasn't changed between the two. A file with a set-ID or sticky bit
isn't stamped. A killed install can leave a stage behind. The next install
into a root brokkr chose tries to remove it under the lock, before its first
`cargo install`, and warns about any it can't remove. An empty directory
under a stage name is removed. A stage holding anything a stage never
holds is kept, possibly under a `.brokkr-stamp-retire-` name. Anything else
under a `.brokkr-stamp-` name that isn't empty and has no ownership marker
is kept too. brokkr names each one it keeps.

The bins brokkr stamps are the ones Cargo reports building for the package
in its JSON artifact records, at `ROOT/bin` under the executable's file
name, which is what Cargo copies there. brokkr opens and checks every such
file before it stamps the first, and fails naming the bin when one is
missing, isn't a regular file or has a set-ID or sticky bit. When those
bins differ from what `--names` predicts, install warns that the listing
is wrong for that package. That the file is the one this install wrote
assumes nothing else installs into the root or changes where `ROOT/bin`
leads while brokkr runs, and that the file's bytes don't change while it is
stamped.

Before the first `cargo install`, brokkr plans every package: its arguments,
its root, and whether it needs `objcopy`. A path Cargo can't take, a failed
config read, or a missing `objcopy` for a package `--names` says has bins
stops the install before anything is published. What Cargo decides itself,
such as a failed build or a bin another package already installed, still
fails partway, and the packages before it stay installed and stamped.
There is no resume record: rerunning install runs every package again from
that moment's inputs.

A package listed twice in `[bin] install` is installed twice, in place, and
`--names` lists its bins twice.

brokkr samples the commit and the clean bit once per package, under the
lock and before the first cargo runs. It samples at the git top level of the
package's own directory, which need not be the directory you ran install
from. brokkr checks HEAD before and after reading status. If HEAD moves
during that sample, install stops before it publishes any binaries.
Submodule changes, prose, config files and tracked files under `.brokkr`
count as changes. Untracked `.brokkr` state and verified edits brokkr makes
under the lock, such as a moved toolchain pin or a filtered cargo config,
are exempt, since they are the project's configured install policy at that
commit.

After the lock wait, before it edits the checkout, `install` checks which
directory supplies `brokkr.toml`, even if neither directory had one at
startup. It refuses a different selection, or any change to the contents or
resolved path of `brokkr.toml` or a file it includes. For a FIFO or device,
brokkr checks the resolved path and file identity and uses the first read. A
writer only needs to supply the config once. An edit to the user config
doesn't refuse, since none of its sections takes part in an install.

To know where the bins land, brokkr passes the Cargo home as `--root`.
It anchors a relative `CARGO_HOME` at Cargo's working directory and keeps its
path components for the ledger. For binaries, brokkr follows Cargo's
publication rule and collapses `..` in `ROOT/bin` before following symlinks.
If `CARGO_HOME` is empty or unset, brokkr uses `.cargo` under
the home directory. Cargo takes `--path` and `--root` as UTF-8 text, so brokkr
reports a path that can't be passed to either option.

When `CARGO_INSTALL_ROOT` is nonempty or an install config sets `install.root`,
brokkr leaves the root to Cargo and warns that the bins have no stamp.
brokkr checks config from both the package directory and the directory where
install runs.
Outside a git checkout or before its first commit, brokkr reports that the
bins have no stamp. The Git reads that locate the checkout and resolve HEAD
are interruptible and have no wall deadline. If Git fails to run or reports
an error reading the
checkout, brokkr fails before installing any package. If brokkr cannot write
a stamp after installing a bin, it fails the command and names the bin.

`brokkr version` and `brokkr --version` print brokkr's stamp and protocol.
The `build generation:` number advances when brokkr intentionally
invalidates builds. The `build schema:` number identifies the format
of the build store's records. A change of format can preserve builds
without advancing the generation.

The `front:` line shows the selected front end and its stamp. brokkr
looks beside itself and then on `PATH` for its compatibility ID. If
neither has it, brokkr tries the plain name and reports the fallback.

The banner shows
the first nine hex digits of the commit as the build script saw it, with
`-dirty` for changes Git reports, and `-unknown` when the script resolves
HEAD but can't confirm its status.

The `shipped:` lines read the guard and results server beside the running
brokkr. Which guard Cargo uses depends on that invocation's config and
environment. The `helper:` line reads the privileged trim helper at its
fixed root-owned path. brokkr reads these files without executing them.
A valid stamp shows the commit's first nine hex digits and adds `-dirty`
for an unclean tree. The lines also flag a different commit and report
missing files and unstamped builds. brokkr reports malformed and duplicate
stamps as unreadable.

The `server:` line reports the stamp in the same short form, along with the
protocol from the server named by the user-wide `results_server` setting.
brokkr makes one request with a 10s deadline. The output flags a different
commit or protocol and reports an unconfigured server, a failed request or
an invalid identity. The command exits 0.

The stamp doesn't see:

- edits made while install runs
- changes git is told to hide (assume-unchanged, skip-worktree)
- ignored build inputs
- path dependencies outside the checkout
- whether cargo was right that an artifact was fresh

`[[install]]` copies aren't stamped.

### --preview

Run the installed `brokkr install --preview` in the root of brokkr's
checkout before you install it. The first two lines give the forecast
for this host. For example, a store migration can keep builds but still
require an empty queue.

```text
builds kept
wait until no commands run or wait
coexistence generation 1 to 2: older commands cannot read the new store
```

By default brokkr reads `compatibility.toml` in the checkout root,
including local edits. After fetching, pass `--commit ID` with the full
Git commit ID to read that commit's declaration without checking it out.
The preview skips project detection, builds nothing, takes no brokkr
lock and writes no history. It skips config recovery and the results
server.

Brokkr compares two numbers with the ones compiled into the installed
binary. Equal build generations mean the release declares that it keeps
builds. A higher one means rebuilding. Equal coexistence generations
mean commands can keep running or waiting across installation. A higher
one means you need to wait for them to finish. Each increase prints
the latest declared reason. The forecast can't detect an undeclared
change or tell whether the checkout passed its tests.

A lower number leaves that answer unknown. Both answers are unknown if
brokkr can't identify itself at the install destination or read and
recognise the declaration. Wait for an empty queue and no running
commands whenever coexistence is unknown. This includes the first
upgrade from an installation without a coexistence declaration.

For a declared loss, brokkr lists projects from this account's existing
build stores. It looks for the project at the target directory's parent
or one level above. Custom target locations can leave projects out.
Times are the last full check on this hostname that passed its phases
and rebuilt every observed unit, across profiles. A missing sample,
busy or unreadable history, or a database in write-ahead logging mode
gives `unknown`. Brokkr stops looking up projects after a second and
reports an incomplete list if it runs out of time. The times describe
past runs. How much the next check rebuilds can vary.

`--json` prints one object. Both `builds_kept` and `install_while_busy`
are booleans or `null` for unknown. `reasons` lists explanations.
`cold_check_us` maps project paths to microseconds or `null`. It is empty
without a declared loss or known projects. All forecasts exit 0.

### --names

`brokkr install --names` prints the bin names `install` would install, one
per line on stdout, for the same packages, and stops. It builds nothing.
In a configured tree, brokkr takes the global lock for the listing when
`disable_toolchain` or `strip_rustflags` is active, or when it needs to recover
an interrupted edit to the toolchain pin or Cargo config. The lock's
free-space check applies in those cases. A project with `install_enabled =
false` gets an empty listing before any of that.

brokkr lists a bin when the package's default features enable each of its
`required-features`, following only the package's own feature table, since
`install` passes no feature flags. Two cases make the command fail naming the
bin rather than guess:

- a bin that requires a dependency's feature (`dep/feat`)
- a bin whose answer depends on whether a `dep/feat` entry also enables an
  optional dependency's implicit feature

`install` itself still installs and stamps such a package, since it stamps
what Cargo reports building rather than this prediction.

### Locked by default

brokkr passes `--locked` to `cargo install`, so what `check` was green on is
what gets installed. `cargo install --path` doesn't read the workspace
`Cargo.lock`. Left to itself, it re-resolves every dependency to the newest
semver-compatible version available at install time, which shows in its
output as `Locking N packages to highest Rust VERSION compatible versions`.

That would make `install` the one command in the workflow that disagrees
with the others about the dependency graph. `check`, `test`, `run` and
`check`'s own member-check phase all resolve against the committed lockfile,
so a green gate says nothing about a re-resolving install. An upstream crate
that publishes a breaking minor can break the deploy of a tree whose last
commit was days ago, in a dependency, on a version no test compiled. A
lockfile exists so that what ships is what was tested, and re-resolving at
install time throws that away.

`--unlocked` restores cargo's default for when you want the newer graph.
The better way to adopt it is `cargo update`, a `check` and a commit, so the
lockfile records the decision.

A tree with no `Cargo.lock` is re-resolved either way. Cargo refuses
`--locked` without one, so brokkr omits the flag and prints a line saying
the install isn't the resolution `check` validated, rather than aborting.
"No lockfile" means none at the `workspace_root` cargo metadata reports,
where cargo reads it for every member, so invoking from a member
subdirectory still installs locked.

`install` takes no feature flags. It closes the session workflow and ships
the project as configured, and what it ships shouldn't depend on which
instrument you last enabled to take a measurement. `install` and `run`
share the build-purpose resolver and the `[bin]` section; `run`'s feature
selection is per invocation and reaches nothing else.

A multi-crate workspace names its shippable packages explicitly:

```toml
[bin]
default = "ba"
install = ["broadarrow-ba", "broadarrow-worker",
           "broadarrow-daemon", "broadarrow-web-bridge"]
debug = true
```

This config gives four `cargo install --debug --locked --path DIR` runs, in
that order. Two namespaces are at work. `default` is a target name (`ba`,
what `cargo run --bin` takes), while every `install` entry is a package name
(`broadarrow-ba`). They aren't interchangeable, and a workspace that names
its crates `PROJECT-THING` while their binaries stay short, the common
shape, never sees the two agree. An `install` entry that selects no
bin-carrying package is refused, and when a bin target of that name exists
the refusal names its package, or every package that has one. `debug = true` puts both commands on the
dev profile; `brokkr install --release` overrides it for one run, and
`install_profile = "release"` makes release the standing install default
while `run` and `serve` stay on dev.

Without `[bin] install` or `install_paths`, brokkr installs the workspace's
sole bin-carrying package. Several bin-carrying packages are an error
listing them, not an index. Unlike `run`, `install` takes no target
argument, so you can't type anything to resolve the ambiguity in the
moment. The answer is a `[bin] install` list, or `install_paths` globs
selecting packages by directory, and the error says so. A `[bin] install`
entry naming a package with no bin target is an error too, not a silent
skip; an `install_paths` glob leaves such packages out, but one that
selects none with a bin target is an error.

This installs every binary under `bins/` but one, including binaries added
later:

```toml
[bin]
install_paths = ["bins/*"]
install_except = ["app-sandboxed"]
```

`install` and `install --names` resolve the same selection, and so does the
install gate `brokkr check` runs. Under `install_enabled = false` the check
gate still uses the configured selection.

### Post-install steps

`[[install]]` declares what a project needs on the machine besides its
binaries, such as a Claude Code plugin folder under `~/.claude`, a shell
completion or a man page. `install` runs the steps after every package has
installed:

```toml
[[install]]
name = "claude-mod"
copy = { from = "mod/orchestrate", to = "~/.claude/skills/orchestrate" }

[[install]]
name = "completions"
run = { command = "orchestrate completions zsh > ~/.zfunc/_orchestrate" }
```

A build script can't do this job. It can't tell an install from a `check`
or a release `test`, cargo skips it when its inputs are unchanged, so a
deleted copy is never restored, and it would write outside `OUT_DIR` under
every command.

Each entry has a unique `name` and exactly one action key, holding that
action's own table. brokkr runs the steps in the composed order of the
config, once per `install`, including one where cargo found nothing to
rebuild. An entry that an including file redefines by `name` moves to the
including file's position, as with every other named array.

brokkr checks every step before the first `cargo install` runs, except that
a copy source an earlier `run` step may generate may be missing then. It
checks each copy step again just before it runs, and announces each step
with an `[install]` line when it starts. The first step that fails stops the
rest and fails the install with exit 1, naming the step; the binaries and
any earlier steps stay installed. The user-wide `brokkr.toml` can't declare
steps.

**`run = { command }`** runs `sh -c command` from the build root, under the
lock `install` holds and inside the same `disable_toolchain` window as the
cargo installs, with inherited output. A non-zero exit, a signal death or a
failure to start fails the step. A command that itself runs a locked brokkr
command refuses rather than wait on its own parent.

**`copy = { from, to }`** publishes the file or directory `from` at `to`.
`from` is a plain relative path inside the project root, where `brokkr.toml`
lives, while `run` starts in the build root instead. A symlink on the way to
`from` may lead anywhere inside the project root; one that leads out of it
refuses the step, and so does a symlink at `from` itself. `to` is absolute
or starts with `~/`, and its last name may not start with
`.brokkr-install-`. The copy has regular files and directories with their
permission bits, all on one mount and nested at most 256 levels below
`from`; a symlink, special file or mount point anywhere in `from` refuses
the step.

Copy steps need Linux 5.8 or later, for mount ids and `openat2`. On an
older kernel `install` refuses before the first `cargo install`. brokkr
reads the source and writes the destination through directories it opened
and checked, never by looking a path up again, so a directory renamed or
swapped on the way can't redirect a read or a removal.

brokkr owns the destination exclusively: every install replaces it
wholesale, so a file deleted from the source is gone from the install.
brokkr never overwrites a change you made inside the destination by hand;
the change makes the next install refuse, as below.

brokkr checks that ownership before it writes anything. `install` replaces
a destination only when it is absent, or holds exactly what this project's
step of that name last installed there. It judges that by a fingerprint of
paths, types, permission bits and bytes, kept in `~/.brokkr/install/`.
Ownership is by project and step name, so renaming either makes the old
artifact foreign.

- A destination brokkr didn't install, or that another step installed, is
  refused on sight, without being read: pick a `to` of the step's own.
- A destination changed since this step installed it is refused too, naming
  the remedy: remove it, or undo the change.
- When the source is unchanged, the step reports the destination up to date
  and writes nothing.

Ownership, timestamps, xattrs and hard links aren't part of the
fingerprint. A destination may not:

- contain the home directory, the project or build root, the source, or
  `~/.brokkr`
- lie inside `~/.brokkr`
- nest with another step's destination, or with a destination any project
  still holds
- be the object another destination brokkr holds names under another
  spelling, such as a case-folded name
- be absent beside an interrupted install brokkr couldn't resolve, in the
  same directory, since brokkr can't tell whether the two names fold
  together

brokkr follows a symlinked parent, such as `~/.claude` pointing into a
dotfiles repo; the destination itself is never a symlink. brokkr creates
missing parents only once every check has passed.
When a copy will write, brokkr checks capacity for its staging parent
and ownership registry before creating any missing parents.

brokkr judges these rules on canonical paths, and also by the identity of
the destination and its ancestors, so a bind mount or other alias of a
protected directory, or of another destination brokkr holds, is refused.

When brokkr can't inspect a destination it holds, such as one on a stale
network mount, it refuses only a copy whose path lies above or below that
destination's path. Unless that destination's own install was interrupted,
the refusal names the ownership record to remove if it is gone for good.

brokkr misses two kinds of alias: one of a destination it can't inspect, and
a bind mount of a protected directory's subdirectory. Missing one can't make
brokkr replace anything it didn't install: a replaced destination must match
its fingerprint, and a fingerprint never crosses a mount.

brokkr stages the new copy in a private `.brokkr-install-RANDOM` directory
beside the destination and swaps it in with one atomic rename, so the
destination path always names either the old artifact or the new one.
brokkr journals every step of that exchange, and the next `install`, of any
project, finishes or undoes one a crash interrupted, with an `[install]`
line for each. When the staged copy turns out equal to the installed one,
brokkr keeps the installed one and swaps nothing.

For a destination inside the home directory, brokkr syncs its parents and
the registry under `~/.brokkr` from the home down whenever an install
writes them. It takes the home itself, and any symlink on the way, as
durable, so once a journal names them a crash never loses the
destination's parent or the registry. Outside the home, brokkr syncs only
the parents an install creates, as it creates them. A parent created by an
install that died before its sync stays unsynced for every retry. A later
crash that loses it leaves that destination's journaled install
unresolvable, blocking it until you clean it up by hand.

What isn't promised:

- A reader that walks the artifact while it is swapped can see files of
  both versions.
- The destination must not be written while brokkr replaces it. A write
  through a file already open on the old copy can escape the check that
  otherwise preserves an unexpected object rather than deleting it.
- Nothing else may create `.brokkr-install-*` names.

brokkr leaves an install it can't resolve in place, warns about it, and the
install blocks its destination until you clean it up by hand. That includes
one whose tree is deeper than the depth limit, which an older brokkr could
stage, and one whose cleanup meets a mount inside the staging directory;
brokkr never removes through a mount. A record file in `~/.brokkr/install/`
that can't be read, or that holds a journal no brokkr transaction writes, is
warned about on every install and refuses every copy step, since brokkr
can't rule out a claim it may hold. brokkr never acts on such a journal.
`run` steps and installs without copy steps are unaffected.

Removing a step from the config doesn't uninstall what it installed. The
artifact stays, and brokkr refuses a later step that targets the same path
until you remove it. The step's ownership record stays too, even once the
artifact is gone: brokkr can't tell an artifact deleted for good from one
moved aside, and an unchanged one that comes back is still that step's to
replace. A gone destination holds no claim. If brokkr creates that path
as a parent for another copy, it records the directory's device and inode.
While they match, brokkr treats it as a parent unless its contents and modes
match the original fingerprint again. An empty directory at that path counts
as a parent too, so an install that died before recording the one it created
doesn't block its retry.

## Profile

A named Cargo program owns the profile described in "Programs". Raw Cargo
runs, `build` and `install` choose the profile in this order.

1. `--debug`, `--release` or `--profile NAME`, mutually exclusive, which
   clap rejects together
2. `[bin] install_profile`, for `install` only
3. `[bin] profile`
4. `[bin] debug`
5. release

With nothing configured, all three build release. A project that develops on
dev and deploys release sets `debug = true` and `install_profile =
"release"`. A `serve` of a raw target follows `run`.

If you set both `profile` and `debug`, brokkr warns once about the conflict, even
when a command-line flag chooses the profile.

`run` and `build` pass `--release` for release. `install` passes `--debug`
for dev because cargo install already defaults to release. All three pass
`--profile NAME` for a custom profile, which builds into `TARGET/NAME/`.
`--profile dev` and `--profile release` select the built-in profiles. Cargo
checks that a custom profile exists.

## Lock and toolchain

`run`, `build` and a full `install` wait for the global per-user lock. A
concurrent bench run means `[lock] waiting for the brokkr lock ...`. When
`disable_toolchain` is set, brokkr moves a foreign checkout's pinned
`rust-toolchain.toml` aside for the build, as under `check`.

`run` holds the lock for the program's whole run, not only its build: brokkr
serializes the program against benchmarks, and `brokkr lock` and `brokkr
kill` track it. The program therefore can't itself be a locked brokkr
command, since `brokkr run brokkr -- test NAME` would wait on its own parent
forever. It refuses at once instead, naming the remedy: run the built binary
(`target/debug/brokkr`) or an installed one directly, outside `run`. See "A
descendant of the holder refuses rather than waits" in `brokkr man
hygiene`. A program that serves rather than finishes, such as a dev server
its clients must reach while it runs, belongs under `brokkr serve`. That
releases the lock once the server is up and refuses only measurements while
it lives (`brokkr man serve`).

## Unconfigured trees

With no `brokkr.toml`, the working directory is the project root and there
is no `[bin]` section. Discovery, the bare index, and the sole-runnable and
sole-package rules all still work. A `brokkr.toml` can set defaults,
declare programs and add post-install steps.

## Exit statuses

`run`, `build` and `install` exit with these codes:

| Code | Meaning |
| --- | --- |
| `0` | Success, including the bare `brokkr run` target index. |
| `1` | A failed build or install, a refusal, or a target killed by a signal brokkr didn't send. |
| `2` | A clap usage error. |
| `130` | An accepted interrupt or graceful stop. |

`brokkr run` passes the program's non-zero exit through as it is, so its
code can coincide with one of brokkr's own; the command output tells them
apart. The
codes of `check`, `test` and `clippy` are on their own pages (`brokkr man
check exit-codes`).
