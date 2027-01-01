# brokkr.toml

`brokkr.toml` is the per-project config brokkr reads from the project root.
This page covers the core of the schema that applies in every project: where
the file lives, the user-wide layer, `include`, the top-level keys and host
sections, and the reference sections for each core key and table. Each `##`
section is addressable on its own: `brokkr man config lints` prints that
section and nothing else, `brokkr man config include bin` prints two, and
bare `brokkr man config` lists them.

The rest of the universal schema is split by subject:

- **Source-convention gates** (`[gremlins]`, `[header]`, `[[textlint]]`,
  `[textlint_preset]`, `[[script_check]]`, `[manifest]`,
  `[[dependency_rule]]`, `[rustdoc]`): `brokkr man conventions`
- **Sweeps and test policy** (`[[check]]`, `[[lint_sweep]]`, `parallel`,
  `[test]` and its profiles, `[[quarantine]]`): `brokkr man sweeps`
- **Script benches** (`[bench.*]`, `[bench_params.*]`, `[data]`):
  `brokkr man bench-config`

Project-specific config blocks live in their own docs. Bare `brokkr man`
lists a project's page only in that project's tree, but the page opens by
name in any tree:

- **Datasets** (`[HOST.datasets.*]` pbf, osc, pmtiles and polygon):
  `brokkr man datasets`
- **`[litehtml]`**: `brokkr man litehtml`
- **`[sluggrs]`**: `brokkr man sluggrs`
- **`[mogwai]`**: retired with the `brokkr mogwai` command. It still loads
  in a mogwai project, whatever it holds, unvalidated and with a warning,
  and stays in the composed config a script's `config()` sees. mogwai
  benchmarks through script benches (`brokkr man bench`).
- **`[piners]`**: retired with `brokkr corpus` and `brokkr corpus-results`.
  It still loads in a piners project, whatever it holds, unvalidated and with
  a warning, and stays in the composed config a script's `config()` sees.
  piners runs its parity corpus through its own in-tree tool.
- **`[dellingr]`**: retired with the `brokkr dellingr` driver. It still loads
  in a dellingr project, whatever it holds, unvalidated and with a warning,
  and stays in the composed config a script's `config()` sees. dellingr
  benchmarks through `[bench.*]` (`brokkr man bench-config`).
- **`[ratatoskr]`**: retired with `brokkr service`, `sync` and `mock-serve`.
  It still loads in a ratatoskr project, whatever it holds, subtables
  included, unvalidated and with a warning, and stays in the composed config
  a script's `config()` sees. ratatoskr runs its harness, sync benches and
  gates through its own in-tree tools.

pbfhogg uses script benches and generic commands (`brokkr man pbfhogg`).

## Location

brokkr looks for `brokkr.toml` in the working directory it records at
startup, then in its **immediate parent**. A deeper search could attach to
a stray `brokkr.toml` in a home directory or an unrelated enclosing project.

If a candidate's metadata lookup fails with an error such as a symbolic
link loop, brokkr warns on stderr and continues the search. A missing
file is skipped silently.

Run `brokkr env` to see the selected path and its `project` value. The
`checkout:` line gives the build directory's Git revision. The `tools:` line
includes the running brokkr binary's version and build stamp.

If neither directory has a config, brokkr prints `project cfg: none found` and exits 0.
You still get the host report with tool versions and store sizes. Without a
project, brokkr skips configured paths and datasets, so `--hash` has nothing
to hash. If brokkr finds a config but can't load it, all modes of `env` fail.

The one-level-up layout is for driving a checkout that isn't yours: brokkr's
state (`.brokkr/`, `data/`) stays in the parent and the foreign repo stays
clean. That layout splits two roots which coincide in the ordinary case:

- **Project root**: the directory holding `brokkr.toml`. It anchors
  `.brokkr/`, `data/` and every other brokkr-owned store.
- **Build root**: the working directory, where cargo and git run.

The build root is always the working directory. brokkr deliberately never
descends from the config directory to find the checkout: one config directory
may sit above several, and guessing which you meant is how a command operates
on the wrong tree.

brokkr's own Git commands look for the repository from the directory they run
in. They ignore the variables that name another one, such as `GIT_DIR`,
`GIT_WORK_TREE` and `GIT_INDEX_FILE`. Git exports some of these to hooks and
aliases. Two things follow:

- A brokkr command in a commit hook judges the files on disk and the checkout's
  own index, not the temporary index Git makes for `git commit -a` or `git
  commit PATH`.
- brokkr can't use a repository that Git finds only through `GIT_DIR`, or
  objects it finds only through `GIT_ALTERNATE_OBJECT_DIRECTORIES`.

Git configuration set in the environment still applies. The programs brokkr
runs for you, such as tests, scripts and cargo, inherit all of these variables.

**Run brokkr from inside the checkout, or name the checkout with `-C`, not
the directory holding `brokkr.toml`.** From the config directory, every
cargo-driving command would point at a directory with no `Cargo.toml`. brokkr
refuses by name (`no Cargo.toml in DIR or any parent`) rather than forwarding
cargo's own error, which walks to the root and reads as though the project
were broken.
Config-only commands (`man`, `results`, `history`) work from either
directory.

### Another directory

`brokkr -C DIR COMMAND` runs any command as if you had started brokkr in
`DIR`. This example checks and installs two other checkouts:

```sh
brokkr -C ../pbfhogg check
brokkr -C ~/Programs/nidhogg install
```

The option goes before the command. After the command, `-C` is an error or
belongs to a program the command starts, as with `brokkr lock run -- git -C`.
You can repeat it, and each `DIR` is relative to the one before.

`DIR` replaces the working directory for everything the command does:

- **Project**: brokkr looks for `brokkr.toml` in `DIR` and its parent. `DIR`
  is the build root.
- **Relative paths**: a path that brokkr would resolve against your working
  directory, from an argument or the environment, resolves against `DIR`.
  Your shell expands `~` and globs first, in its own directory.
- **Programs**: a program that brokkr would start in your working directory
  starts in `DIR`. `PWD` is set to `DIR`.
- **Records**: the lock, the queue, `brokkr history`, worktrees, serves and
  stacks record what they would if you had started brokkr in `DIR`. The
  recorded command omits the leading `-C` options.

brokkr first prints `[dir]     working in DIR` on stderr, with the absolute
path. Relative paths in the output are relative to that directory, not to
yours. Commands that brokkr suggests don't include `-C`, so check which
checkout one is for before you run it.

`-C` doesn't narrow a command. `brokkr -C DIR kill` stops the commands of
every checkout with that project key (`brokkr man hygiene kill`), and `brokkr
strays` still covers the host.

If brokkr can't enter `DIR`, the command doesn't run. brokkr prints `-C:
cannot enter DIR` with the reason and exits 1, or 125 for `lock run`. An empty
`DIR` is refused too, so an unset shell variable can't select the current
directory.

### Unfinished repairs

A gremlin repair that was interrupted, or is still running in another brokkr,
leaves `brokkr.toml`, a file it includes or the user-wide config half
written. brokkr then reads the file's original contents from the repair's
backup, warns on stderr with both paths, and leaves the file as it is.

`brokkr check` finishes the repair in a checkout whose gremlins phase scans
the file (see `brokkr man check gremlins`). If no checkout selects the file,
directly or through a link, repair it by hand, then delete its backup.

If brokkr finds a backup but the damaged file doesn't match the repair, the
config error names the backup.

## User config

A second, optional config lives at `$XDG_CONFIG_HOME/brokkr/brokkr.toml`,
falling back to `$HOME/.config/brokkr/brokkr.toml`. An empty or relative
`XDG_CONFIG_HOME` counts as unset, as the XDG spec says, rather than
resolving against the working directory. The user config holds the
conventions that belong to you rather than to any one tree, and it applies in
every project brokkr detects.

Set `HOME` to an absolute path so brokkr uses the same per-user state from
every working directory. A relative `HOME` stops commands before they open
the lock, command history or user config. This applies even if you set
absolute XDG directories or override the user config path. CLI help is
still available. `brokkr --version` prints the `HOME` error on its server
line and exits successfully.

The user config accepts these top-level keys and nothing else:

| Key | |
|---|---|
| `[[textlint]]` | rules, exactly as in a project config |
| `[textlint_preset.NAME]` | presets for those rules |
| `[[script_check]]` | gates, exactly as in a project config |
| `results_server` | where your script-bench runs go; user-only (`brokkr man config results_server`) |
| `build_env` | names of inherited build variables to treat as configured (`brokkr man config build_budget`) |
| `build_budget`, `build_free_percent` | how much the builds of all projects may take; user-only (`brokkr man config build_budget`) |

Any other key (`project`, `[[check]]`, a host section, `[bench.*]`) is an
error naming the file. The rest of the schema describes one project (its
datasets, its sweeps, its bin targets) and has no meaning machine-wide. A
project-shaped key in a machine-wide file is a mistake, not a setting, so
brokkr rejects it rather than silently ignoring it.

brokkr interprets `[[textlint]]` `paths` globs and `[[script_check]]`
commands against each project's own tree, exactly as if you had written the
entry in that project's config. One exception: a project that declares no
complete profile doesn't refuse a user `[[script_check]]` with
`when = "gate"`, as it would its own. That check runs under a complete claim
and is logged as not run on every other run.

brokkr resolves presets after composing all config layers. A user rule can
use a project preset. A project rule that uses a user preset loads only on
machines that have the user config.

brokkr silently drops an unreferenced preset table defined only in the user
file, before validating its fields. The user file is shared by every project,
and most use only some of its presets; a project can also orphan one by
shadowing its last user rule (the opt-out below). An unreferenced preset
defined in any project layer is a load error.

**Merging.** The user file is the lowest-precedence config layer. Its entries
run first, followed by included project files and the project's own file.
Shadowing is by `name`: a higher layer that reuses a lower entry's name
replaces it outright. That is the opt-out: a project that must not run a
personal rule redefines it under the same name, with no suppression syntax to
remember. brokkr composes the layer before it parses config sections, so
named entries and presets resolve across the same complete config.

**Trees with no brokkr.toml.** `check` runs in any Rust and git repo, and the
user layer applies there too. A repo that never adopted a `brokkr.toml` is
where a personal convention is likeliest to be the only rule there is. With
nothing to merge into, the user entries stand alone: `check` runs its
gremlins, textlint and `script_check` phases from them and skips the
config-driven rest. It keeps the user config it read at startup through the
lock wait, so an edit during the wait applies to the next run.

**Overriding the path.** `BROKKR_USER_CONFIG=/path/to/file` reads the layer
from somewhere else. `BROKKR_USER_CONFIG=` (set, empty) switches it off
entirely, `results_server` included, for a CI job that must see only the
project's own rules. If the override names a missing file, brokkr warns and
continues without the user layer. A missing default file is silent. An
unreadable or malformed file fails config loading.

`brokkr env` prints a `user cfg:` line with the path used during config
loading and the entry counts for a loaded layer. It reports `absent` if the
file was missing. The line appears when config loading had a path to try.
When `results_server` is set, `brokkr env` also prints a `bench runs:` line
naming the server.

## results_server

The user-only `results_server` key names a `brokkr-results-server`
(`brokkr man results-server`) by URL:

```toml
results_server = "https://bench.example.ts.net:8443"
```

With the key set, `brokkr bench` publishes every run there and
`brokkr results` reads script-bench runs from there, in every project. brokkr
neither reads nor writes the local `$XDG_DATA_HOME/brokkr/bench.db`. Without
the key, everything stays in that local file, and so it does when
`BROKKR_USER_CONFIG=` switches the user layer off.

The URL must satisfy all of these:

- The scheme is `http://` or `https://`, with a host.
- A port, if given, is a number.
- It has no credentials, since the server has no authentication.
- It has no query or fragment.

A path is a prefix for a proxy that routes by path. brokkr drops trailing
slashes and sends every request to the path with `/bench` appended. An
invalid user value fails config loading and names the file. Commands that
can ignore config errors, such as `brokkr man`, still run. `brokkr --version`
reports the user config error in its server line and exits successfully.

The key belongs to you, not to a project. Composition takes it out of the
user layer before any merge, so it never appears in the composed config or in
a run's stored config. A project's `brokkr.toml`, or any file it includes,
that sets it to a value is an error naming that file. A `[results_server]`
table there is a host section.

## include

A top-level `include` lists further config files that brokkr folds in beneath
the file naming them:

```toml
project = "pbfhogg"
include = ["../shared/hosts.toml", "../shared/checks.toml"]
```

Any key of the project schema may appear in an included file (host sections,
datasets, `[[check]]`, `[lints]`) except `project`, which belongs to the
project's own `brokkr.toml`. Included files may `include` more files in turn.

**Precedence.** A file's own keys override everything it includes, and a
later include overrides an earlier one. Merging is key by key:

| Both sides hold | Result |
|---|---|
| a table | merged recursively, so a host section may be split across files |
| an array of tables (`[[check]]`, `[[textlint]]`, `[[script_check]]`, ...) | joined, included entries first; an included entry whose `name` the including side reuses is dropped (the user layer's shadowing rule). A bench's `changelog` and `before` are replaced whole instead |
| anything else | the including side's value replaces the included one |

**Paths.** brokkr resolves these relative paths beside the config file
that sets each key, following symlinks to the config file's real directory:

- `include` entries
- a bench's `script_file`
- `bench_lib` and `bench_tests`
- `bench_scripts` and each `bench_scripts_exempt` entry

See `brokkr man bench-config` for the bench keys. Other paths keep the
meaning they have in `brokkr.toml`. For example, relative dataset paths
resolve against the including project's root.

**Repeats.** brokkr compares canonical paths. Two hard links to the same
file have distinct canonical paths, so brokkr merges both if you include
both. Unnamed entries such as `[[dependency_rule]]` then appear twice.

**Errors, not skips.** Each of these is an error naming the file that
included it:

- a missing, unreadable or malformed include
- a cycle
- a second visit to the same canonical path

A file is read to its end, so `brokkr.toml`, an include or the user-wide file
may be a link to `/dev/null` (an empty file) or a FIFO, which brokkr waits on
until its writer finishes. A read stops with an error at the first NUL byte
or byte that isn't UTF-8, which no TOML file contains (a gremlin repair's
unfinished write is the exception, see "Unfinished repairs"), so a link to an
endless device such as `/dev/zero` fails at once. Include chains have no
depth limit.

**Dataset registration.** brokkr reads dataset tables from the composed
config but never writes them. The project's own dataset tool owns
registration: in pbfhogg, `pbfhogg-datasets`, run through
`brokkr run --with pbfhogg pbfhogg-datasets`, writes registrations during
dataset download and snapshot promotion, and its locking and publication
rules are pbfhogg's to document. See `brokkr man pbfhogg`, which only a
pbfhogg tree lists but any tree opens. Such a tool may
leave `.NAME.registry.lock` files beside the config files it composed.
brokkr never reads them, but one inside the checkout that Git doesn't ignore
makes a measured run dirty like any other untracked file.

**Clean-tree checks.** Included files inside the checkout are exempt from the
measured-run dirty check, as is `brokkr.toml`.

## Top-level shape

A `brokkr.toml` names its project and then holds reserved sections and host
sections:

```toml
project = "pbfhogg"

[plantasjen]
data = "data"
scratch = "data/scratch"
target = "target"
worktree_keep = 6
drives.source = "nvme"
drives.data = "ssd"
features = ["linux-direct-io", "linux-io-uring"]

# Map-data projects add [HOST.datasets.*] tables here
# (brokkr man datasets).
```

brokkr consumes `include` while it composes config layers. It parses the
other reserved top-level keys as their named sections. An unrecognized table
is a legacy hostname section (`brokkr man config host-sections`), and an
unrecognized non-table value is rejected.

`[litehtml]`, `[sluggrs]`, `[ratatoskr]`, `[piners]`, `[dellingr]` and
`[mogwai]` belong only to projects with the matching `project` value; a
section for a different project is a load error. `litehtml-rs` and
`sluggrs` require their matching section. The project docs
listed at the top of this page hold the details.

These reserved top-level keys are parsed as config sections or consumed by
composition:
`project`, `include`, `host`, `litehtml`, `sluggrs`, `ratatoskr`, `piners`,
`dellingr`, `mogwai`, `check`, `dependency_rule`, `test`, `quarantine`,
`capture_env`, `gremlins`, `header`, `textlint`, `textlint_preset`,
`script_check`, `manifest`, `rustdoc`, `deps`, `lints` (and its `clippy`
alias), `bin`, `stack`, `member_check`, `fixture_lint`, `disable_toolchain`,
`cargo_env`, `bench`, `bench_params`, `data`.

The top-level `program` table declares named runs when it has the program
shape described in `brokkr man config program`. A valid legacy hostname
table named `program` keeps its host meaning.

A host literally named `bench`, `bench_params` or `data` (the script-bench
sections, `brokkr man bench-config`) is written `[host.NAME]`.

Some keys are brokkr's only as non-table values. A table with any of these
names is still read as a hostname section:

- the `strip_rustflags = [...]` array
- the `[[lint_sweep]]` and `[[install]]` arrays of tables
- the `bench_lib = "dir"`, `bench_scripts = "dir"` and `bench_tests = "dir"`
  strings (`brokkr man bench-config`)
- the `bench_scripts_exempt = [...]` list (`brokkr man bench-config`)

## Host sections

A host section is a table named after a machine's hostname, holding that
host's options. `[host.NAME]` is also accepted and lets a hostname use a
reserved section name, such as `[host.test]`. A host table must set at least
one supported option, and brokkr rejects unknown fields inside one. Declaring
the same hostname in both forms is a config error.

brokkr matches the full UTF-8 kernel hostname exactly, including case. A
command that needs the name for host paths or run records reports the error
if it can't read the name.

When host sections exist but none names this machine, defaults apply
silently on ordinary commands, since a config shared across machines is
normal. `brokkr env` warns and lists the configured hostnames, which is where
a misspelled hostname shows up. Legacy hostnames are open-ended, so brokkr
interprets any table with a valid host shape as a host, even if its name
resembles a misspelled section. `[pbfhogg]` is an ordinary hostname section;
a `[pbfhogg.library]` table fails to load as an unknown host field.

Datasets belong to a host. brokkr joins relative `data`, `scratch` and
`output` paths to the project root and uses absolute paths as written.
It preserves their spelling so filesystem lookup follows a symlink before
processing a later `..`. The respective defaults are `data`, `data/scratch`
and `data/tilegen`. Each path defaults independently.

Only `brokkr env`'s storage report reads `target`. It uses cargo's target
dir when the key is absent. Inside a worktree slot it reports the slot's
verified target dir instead. When HOME is unset or empty, brokkr cannot
tell whether the tree is a slot, so it reports the ordinary placement with a
warning saying so. Builds and `brokkr clean` use cargo's target dir.

**Host features.** brokkr adds a host's `features` only to script bench
builds. When the host supplies features, brokkr starts with that list and
appends distinct extras from the bench's `features`.

**port.** A host's `port` is for the project's own tools, which read it from
the composed config (nidhogg's do). No built-in command reads it; a script
bench sees it in the resolved view's `host` table (`brokkr man
bench-config`).

**elivagar's host keys.** Elivagar uses `output` for its durable tilegen
store and `[HOST.tilegen.NAME]` for tilegen settings. A tilegen block
accepts any table contents and counts as host content. A script bench sees
both in the resolved view's `host` table (`brokkr man bench-config`).

**verify_reference_budget.** This host key is retired: a host that sets it
loads, and no command acts on the value. The value must still be a valid byte
size, the key still counts as host content, and a script bench can still read
it from the composed config. It bounded pbfhogg's verify reference
cache, which no command writes. `brokkr clean` removes a leftover cache.

## worktree_keep

The host key `worktree_keep` sets how many persistent `--commit` worktrees
this project keeps before brokkr evicts the least-recently-used:

```toml
[plantasjen]
worktree_keep = 6
```

The default is 6. The key is per host because disk is a host property. `0`
is a config error; omit the key to use the default. Zero would evict every
worktree the moment a second was wanted, which looks the same as the feature
being broken.

The default suits the heaviest dependency graph, not the lightest. A cold
worktree build on that graph is costly, and a silent multi-minute stall is a
worse failure than keeping some extra worktrees. A host's `worktree_keep`
lowers or raises it.

**When eviction runs.** brokkr evicts only when it cuts a new worktree, never
on reuse and never on a plain run. The cost then comes with a build you are
already paying for, rather than as an unexplained pause, and a measurement
never becomes destructive merely by happening. A project that stops growing
never shrinks on its own; run `brokkr clean --worktrees` for that.

Eviction makes room for the worktree being cut, so the steady state is
`worktree_keep` worktrees, not one more. The worktree being cut is never
itself a victim, including when it replaces a stale directory of the same
name. The stale directory is removed, or a Git registration a lost one left
at that path is cleared, before anything is evicted, so a cut that has to
refuse evicts nothing. The whole sequence (eviction, replacement, creation, bookkeeping) runs
under the global lock, which stays held through the build and measurement.
A concurrent brokkr can therefore neither evict a worktree mid-build nor lose
a bookkeeping update.

**A growth damper, not a bound.** Retention is per project, so the disk-wide
total grows with the number of projects that use worktrees. Only a global
byte budget could promise never to fill the disk; a count is a proxy for the
real constraint, bytes. The bookkeeping records an order of use and the
last-use time, but not worktree size.

**Least recently used** means least recently in the order of use: each create
or reuse gives the worktree the next number in the file, so a clock step or
two uses in one second cannot reorder them. Records written before that number
existed come first, oldest last-use time first; a name breaks any tie. Before
the Unix epoch the number still advances and the last-use time is left as it
was.

Eviction obeys four rules:

- **A worktree an outstanding serve was built in is never evicted.** A
  `brokkr serve --commit` generation records its slots, and every removal,
  eviction, purge and stale replacement alike, keeps them until the serve is
  stopped or judged gone (`brokkr man serve`).
- **A worktree brokkr can't safely hand to Git is never removed**, by
  eviction, purge or replacement: one Git has locked (`git worktree lock`),
  one whose checkout entry is a symlink or not a directory, and one whose
  checkout belongs to another repository or has a `.git` that doesn't show
  which one it belongs to, such as a standalone repository. Removing a locked one would leave a
  registration Git keeps, and every later cut of that commit would fail.
  brokkr decides this before deleting anything, from the origin repository's
  own worktree list. A lock taken by someone else after that check can still
  stop the checkout's removal once its target dir is gone; brokkr then keeps
  the checkout and says the target went.
- **A worktree with unsaved work is never evicted**, whether or not git
  would have managed to remove it. Unsaved work is an uncommitted change, or a
  commit made in the worktree that no branch, tag or other ref holds: git can
  delete such a commit once the worktree is gone. Put a branch on the commit
  to let the worktree go. brokkr checks only the commit the worktree's HEAD is
  at, not one it was moved away from. If brokkr can't read the checkout's Git
  status or HEAD, it keeps the worktree and includes the read error
  in the retention overage report. The same rule guards
  replacement: brokkr replaces a directory at the name `--commit` wants, not
  checked out at the requested commit, only if it has no unsaved work. One with
  unsaved work or an unreadable one fails the run with its path rather than
  being force-removed.
- **Failures skip and continue**, because housekeeping must not fail the
  measurement you asked for. Skips can hold the count above the limit, so
  brokkr reports any remaining overage each time it runs eviction before a
  cut. Reusing a slot skips both eviction and the overage check.

**Bookkeeping.** brokkr records worktrees in `.brokkr/worktrees.toml` at the
project root, written on both create and reuse. The file is safe to delete;
losing it costs a suboptimal eviction order, never data. A worktree with no
record sorts as oldest, since treating it as freshest would make it
permanently un-evictable. If brokkr cannot read or parse the file during
worktree preparation, it warns once for that worktree, leaves the file
untouched and proceeds without eviction or bookkeeping. Delete a damaged
file to recover. A symlink at that path is read through,
but a save replaces the link with a regular file and never writes its target.
A symlinked `.brokkr` fails the save. As with every brokkr store there, the
directories from `.brokkr` down must be real directories.

Where one project root governs several checkouts (the one-level-up layout in
`brokkr man config location`), they share that one file. Each checkout's
eviction and pruning touch only records named for its own worktrees,
`CHECKOUT_KEY/SLOT_ID`. The key is the checkout's name plus a hash of its
canonical path. New slots use the full commit ID, and reused slots can keep
their historical fixed-width abbreviation. A slot cut beside an interrupted
one adds a number from 2, as in `COMMIT_ID.2`.

**Reuse.** brokkr reuses a worktree only if its checkout matches its commit.
It accepts an untracked `Cargo.lock` in the root or the build directory, and
a moved toolchain pin whose sidecar still matches the committed pin. Both
reuse and eviction count submodule changes even when Git is configured to
hide them. An edited worktree fails admission with its path. Save any edits
you want to keep before clearing the slot with `brokkr clean --worktrees`.

**A tracked `Cargo.lock` goes back to the commit's.** Cargo rewrites a
lockfile that doesn't fit the commit's manifests, so building such a commit
changes its worktree. After the run, and again when a later run finds the file
changed, brokkr writes the committed version back and warns. Every run at the
commit thus starts from the committed lockfile, and Cargo can resolve what is
missing from it to a newer version on another day. To pin another resolution,
commit it.

This covers the `Cargo.lock` in the build directory and in the directories
above it in the checkout. brokkr can't tell Cargo's change from yours, so an
edit you make to that file in a worktree is replaced too. The changed file is
first copied to `.brokkr-lockfiles` in the slot, under its xxh3-128 digest.
That copy goes when the slot does, and eviction doesn't wait for it, so move
one you want to keep. brokkr replaces the lockfile only if its content is the
only change in the checkout. A staged, deleted or linked lockfile, a changed
file mode, or any other edit fails admission as above.

A run that is killed can leave the changed lockfile behind. Until the next run
at that commit puts it back, eviction counts it as uncommitted work and keeps
the worktree.

**Interrupted cuts.** If you stop a run while Git is writing the checkout, or
Git fails there, brokkr removes the unfinished worktree before it exits. A
second Ctrl-C cuts that removal short. If brokkr itself is killed, the
unfinished checkout stays. The next run of the same commit cuts a fresh
worktree beside it and warns with the old path. brokkr can't tell a
half-written checkout from one you edited, so it leaves the old one, and any
Git lock on it, as they are. It never reuses that checkout, and eviction
neither counts nor removes it.

Take anything you need from it, then run `brokkr clean --worktrees`, which
removes it with the checkout's other worktrees. To remove only that one, use the
`git worktree remove` command in the warning. The warning leaves the command
out when Git has no matching registration. If the registration is gone,
brokkr moves the checkout's `.git` file to `.brokkr-gitfile` in the slot, so
that Git commands run there can't change a newer worktree.

A checkout that Git finished, but that a hook or brokkr's own checks then
refused, isn't an interrupted cut. The rules above for clean and edited
worktrees apply to it.

The worktree's target directory also holds Cargo's intermediate build
files. brokkr uses the same directory each time it reuses the slot. If an
earlier build used a separate build directory, expect a cold build the first
time the slot uses this layout. Cargo's build-directory setting interprets
braces as template syntax and requires UTF-8 paths. When brokkr can't pin
the intermediate directory through that setting, Cargo chooses it.

## build_budget

The user-only key `build_budget` limits what brokkr's builds may take on this
machine, in all projects together. `build_free_percent` sets how much of a
filesystem brokkr keeps free by evicting builds. Both go in the user config
(`brokkr man config user-config`):

```toml
build_budget = "300G"
build_free_percent = 10
```

`build_budget` is a string: bytes, or a number with `M` or `G` for MiB and GiB.
Without it there is no limit. `build_free_percent` is a whole number from 0 to
90. The default is 10. Before a build, brokkr evicts down to at least 5%, below
which it would refuse the build (`brokkr man clean disk-gate`), also if you set
less.

Both apply to the build stores, `TARGET/.brokkr-build/` in each cargo target
directory brokkr has built in. brokkr deletes nothing else in a target
directory for them. The store keeps what your configured builds need,
including the default profile for named tests.

You can start brokkr in a workspace member or select it with `-C`.
Within one store, all members use the workspace's Cargo directory.
If members have their own `brokkr.toml` files, each config keeps its own
builds, even when two configs use the same sweep name. If you move or
remove a config, brokkr drops its builds at the next idle collection.
Other configs still keep any builds they share with it.

You can also build two copies of a workspace in the same target directory.
The first keeps its builds. The second gets a private Cargo directory if
any local package has the same name, version and path from the workspace
root. This includes path dependencies outside the member list. Both
directories count toward the same budget. After you remove a checkout,
brokkr removes its private directory when it next collects the idle store.

Changing flags or compiler for one package leaves other packages' builds
alone unless the front end plans them too. With link-time optimization,
selecting one package can still build the whole workspace. The store keeps
those extra builds across unrelated checks while the selection stays
configured. Without a project config, brokkr skips the comparison with
configured builds.

A forwarded feature, profile, platform, manifest, `--config` or `-Z` option
makes a sweep a one-off. A package or test filter alone keeps the configured
build. An inherited build variable such as `RUSTFLAGS` also makes a build
a one-off unless the config declares it. brokkr reports the reason once.

If your shell always sets such variables, list their names in your user
config to count them as configured. This sets no values.

```toml
build_env = ["RUSTFLAGS", "CARGO_PROFILE_DEV_OPT_LEVEL"]
```

For ad hoc builds such as `check --alone`, brokkr keeps the latest build per
command, sweep, part, package, operation and target selection in each
checkout. A part distinguishes members that resolve alone, lane build
settings and undeclared inherited build values. Running a single test
leaves the other test executables in place. Changing features can replace
a selected target's build.

brokkr tracks each *root*, one library, program or test of one sweep, with
what it depends on. When brokkr collects the store, it drops ad hoc roots it
hasn't planned in seven days, even with space to spare.

When a limit is crossed, brokkr can evict builds sooner. It starts with the
root that has gone unused for longest.

1. The root's incremental state goes first. The next build of it takes longer,
   but compiles only what changed.
2. If that isn't enough, its builds go too.
3. brokkr goes on with the next root, and stops when both limits hold.

What a more recently used root needs stays, and so does anything a running
build or a foreground `brokkr run` holds. A served program has its own copies. If a
project needs more than the limits allow, brokkr rebuilds what it evicted each
time, so raise the limit when `evicted ...` appears on ordinary checks. If what is
in use is over the limit by itself, brokkr warns and builds anyway.

A command in one project can evict the builds of another, so no project can set
the limits. A project's `brokkr.toml`, or a file it includes, that sets either key
to a value is an error naming that file.

Concurrent commands sharing a build store must see the same `~/.brokkr/brokkr.lock`
file, including inside sandboxes. If another lock protects a store in use,
brokkr refuses to build or clean there. Wait for the command to finish or
choose a separate target directory. When applying the budget to
other stores, it warns and skips that store. You can switch homes between
runs. Changing Cargo's home can make Cargo rebuild registry dependencies.

`brokkr env` leaves the build store unchanged. It skips stores that need
a schema upgrade until a build or maintenance command upgrades them.

`brokkr env` groups roots that need exactly the same units and lists their
sweeps together. It shows the ten largest groups in each column across the
store and the ten largest by `own` for this checkout, each group once.

- `own` counts units only that group needs.
- `with deps` counts every unit the group needs, so several rows can count
  a shared unit.
- The store total counts each unit once. The last row sums the omitted
  groups' own bytes.

`brokkr env --builds` lists every root separately. Here `own` counts units
only that root needs, so roots with identical units each show zero.
Below the roots brokkr names each package whose test executables take a
large part of the store (`brokkr man check output-warnings`).

## disable_toolchain

The top-level boolean `disable_toolchain` (default `false`) moves the
project's `rust-toolchain.toml`, or the legacy bare `rust-toolchain`, aside
while brokkr holds the global lock:

```toml
disable_toolchain = true
```

rustup then ignores the pin and falls back to its normal default. brokkr
picks no replacement toolchain; it only disables the file. The file lives in
the code tree (the working directory, the build root), where cargo runs.
Combined with the parent-directory `brokkr.toml` lookup, this is the setup
for driving a foreign checkout whose pinned toolchain you don't have or don't
want.

**Tied to the lock.** brokkr moves the file aside the moment it takes the
global lock and restores it just before releasing the lock. Every command
that runs cargo or rustup against the tree therefore takes the lock, so the
pin is disabled while it works. That includes commands that aren't builds in
the timing sense:

- `deps`, which shells out to `cargo metadata`
- `env`, whose target report does too
- `fmt`, since rustfmt is toolchain-pinned

Resolving a host's data, scratch and output paths is config alone and asks
cargo nothing. A command that takes no lock leaves the file alone.

**Restoring.** brokkr restores the file when it releases the lock: on normal
exit, on error, or on a cooperative interrupt. A hard kill
(`brokkr kill --hard`, SIGKILL) during a non-tracked window can leave it
moved aside as `rust-toolchain.toml.brokkr-disabled`. The next locked command
that applies tree policy there adopts the leftover if disabling is still on
and warns that it will restore the pin on exit. If you turn disabling off,
brokkr restores the leftover before running the command, and refuses the
command if it can't, since cargo would run on another toolchain. If you
recreate the pin, brokkr keeps the current file and discards the saved copy
with a warning.

The routine move aside is identical on every run, so a command
that keeps a run log (`check`, `test`, measured runs, `crit`) records it only
there. Any other command prints it as a `[run]` line.

**Worktrees.** A `--commit` build runs in a separate checkout that may have
its own committed pin. brokkr re-points the disable there for the build, so
the worktree's pin is disabled too. The worktree's target directory lies under
your own checkout's, so brokkr also asks cargo where that is. For this it moves
your checkout's pin aside for a moment, asks rustup which toolchain it selects
without it, and passes that one to cargo as `RUSTUP_TOOLCHAIN`. A command you
start inside a worktree does the same. One command never edits a directory
twice at once: when two checkouts it holds (a `run --with` peer and its
program, say) would share one, because their `.cargo` resolves to the same
directory, brokkr refuses rather than let preparing the second undo the
first's edit.

**Outside the lock.** The edit is a real rename in the checkout, so a tool
that doesn't take the lock, such as an editor, Git or a hand-typed `cargo`,
sees the pin missing while brokkr works. A checkout brokkr can't write
refuses at the move.

**What a check reads.** Cargo and rustup see the edited checkout during a
check, and so does every `[[script_check]]` command. A script that lists the
tracked files finds a tracked pin's name in Git and no file there. The `gremlins`,
`header`, `textlint` and `manifest` phases read the project's own files
instead, under this key and `strip_rustflags` alike:

- An edited file has its own name, contents and line numbers, also through a
  symlink. The names brokkr moves files to aren't scanned.
- The gremlin repair edits the file you get back when the lock is released.
- The markdown-only shortcut ignores brokkr's edits. An uncommitted change
  of yours to the pin or the Cargo config still counts as code.

**Listing a package.** `brokkr deps --package-list` reports the project's own
file names, so cargo runs with the pin in place. brokkr moves the pin aside
only to ask rustup which toolchain it selects without it, puts it back, and
passes that toolchain to cargo as `RUSTUP_TOOLCHAIN`. A `RUSTUP_TOOLCHAIN` you
set yourself is kept.

**A newer host toolchain.** When the host toolchain is newer than the pin,
brokkr builds with lints the pinned toolchain doesn't have. That is often the
point, since it lints ahead of the pin, but the failure mode presents three
layers away from its cause. A lint the host knows and the pin doesn't, such
as a freshly deprecated API, meets a `-Dwarnings` in the project's
`.cargo/config.toml` and becomes a hard compile error. The error is in code
no local change touched, and CI, building on the pin, never sees it. Suppress
the unactionable ones with `[lints] allow` (`brokkr man config lints`), which
reaches the clippy phase and the test build alike, or install the pinned
toolchain.

## strip_rustflags

The top-level array `strip_rustflags` removes listed flags from the tree's
cargo config while brokkr holds the global lock:

```toml
strip_rustflags = ["-Clink-arg=-fuse-ld=lld"]
```

It is a plain key rather than a table, so it claims no name a hostname
section could already use.

The key is for a foreign checkout whose own `.cargo/config.toml` has a flag
that is wrong on this host. The case it was written for:

1. The project's `[target.'cfg(target_os = "linux")'] rustflags` names
   `-fuse-ld=lld`.
2. The user-wide `~/.cargo/config.toml` names another linker.
3. cargo joins every matching target table, so the C driver gets both.
4. lld isn't installed, so every link fails in code nobody touched.

cargo can't subtract a flag. `--config` merges arrays, and `RUSTFLAGS`
replaces every config source at once, dropping the project's `-Dwarnings`
with the flag you meant. Moving the whole file aside would drop those too, so
local gates would run laxer than CI.

**What is edited.** brokkr selects the one file cargo reads in `TREE/.cargo`
by cargo's own probe: the legacy extensionless `config` when it can be
opened, else `config.toml`. A selected path that isn't a regular file is
refused. brokkr replaces it with a copy with the listed flags removed, and
puts the original back before releasing the lock. The lifecycle is
`disable_toolchain`'s exactly: the build root on every locked command, the
checkout itself under `--commit`, restored on exit, error, interrupt or
watchdog kill. `brokkr deps --package-list` compiles nothing and lists the
project's own files, so it installs no copy and cargo reads the original.

**What an entry matches.** An entry is a token sequence: a string splits on
whitespace, and an array of strings gives tokens verbatim, for an operand
that contains a space. A `-C` or `-Z` token followed by another forms one
unit with it. So `"-Clink-arg=x"` and `"-C link-arg=x"` are the same entry
and match either spelling in the file, while a payload alone
(`"link-arg=x"`) never matches half of a pair.

Matching is physical deletion from each `rustflags` value of the file, not an
interpretation of rustc's command line. The values are `build.rustflags`,
`host.rustflags`, `host.TRIPLE.rustflags` and every
`target.TRIPLE_OR_CFG.rustflags`. Matching follows these rules:

- brokkr finds every match against the original value before removing
  anything, so removal never creates a new match. It refuses two entries
  matching overlapping runs rather than choosing between them.
- A value with no match stays byte-for-byte as it was, and a file with no
  match anywhere isn't replaced at all. A string value stays a string, its
  surviving tokens rejoined with single spaces, so cargo's merge (strings
  replace, arrays append) is unchanged.
- brokkr refuses to edit a value where a match follows a response file
  (`@path`) or `--`. It also refuses where a match directly follows an
  option that may take it as an operand: a bare short option such as `-o`,
  or a long option without `=`. The operand-less
  `-O -g -v -V -h --test --verbose --version --help` are exempt. What
  another config layer contributes before the value is outside the contract.
- brokkr doesn't follow includes; it edits only flags written in the
  selected file. An entry that matched nothing draws a warning on every run,
  naming any `include` or response file it saw as places the flag might live
  instead.
- When a removal empties every matching target table, cargo falls through to
  `build.rustflags`. brokkr doesn't report such a switch: which table a host
  build matches is the compiler's answer, and for some commands the edit
  happens while the lock is being taken, when no compiler may run.

**Config errors.** brokkr rejects a non-array value, empty entries, entries
that aren't strings or string arrays, and two entries naming the same flag.
It refuses a symlinked config file. The user-wide config layer rejects the
key. Under `include`, the including file's list replaces an included one,
like any plain value.

**What is promised about the file.** brokkr moves the original, never copies
it, and every move is a rename that won't replace an existing file. The one
exception swaps two files and keeps both until brokkr has checked what it
took off the live path (see "Repairing the file" below). brokkr
preserves a concurrent replacement of the live path. A recovery conflict lists
the paths that remain. The temporary copy preserves mode bits and inherits
other new-file metadata. The installed copy starts with a
`# brokkr strip_rustflags` line naming hashes of the original and of
itself. That line is how a later run tells its own untouched install from an
edit. If you settle a conflict by keeping the installed copy, delete that
line.

**Repairing the file.** When the gremlin repair edits a Cargo config that
has a filtered copy installed, brokkr first swaps in a copy filtered from the
repaired text, so cargo builds with what the repair leaves. It then repairs
the original in place. If the run dies in between, the next one puts back the
original, repaired or not. brokkr refuses the repair and leaves the file as it
was in these cases, and you make the change by hand:

- The repaired file isn't valid TOML, or holds a value brokkr refuses to
  edit. A curly apostrophe inside a single-quoted string does this.
- No flag was stripped before, and the repaired file has one to strip.
- The first line would turn into brokkr's own marker line.
- A filtered copy is installed, and the file has a set-user-ID or
  set-group-ID bit, which a write clears.
- A filtered copy is installed, and the filesystem can't swap two files in
  one step.

The next brokkr run in that tree puts back a run that died mid-window,
whatever `brokkr.toml` says by then. brokkr puts a `--commit` worktree back
before checking its cleanliness for reuse. A symlinked `.cargo` directory
works. After an interruption, recover through a checkout path that still
reaches the directory holding the sidecars. Three names next to the file are
brokkr's own while it works: `FILE.brokkr-original`, `FILE.brokkr-installing`
and `FILE.brokkr-displaced`. Changing those by hand, or writing through a
descriptor an editor had open on the file before the window, is outside what
is guarded.

The installed copy and its original count as clean for measurement and
history only when the original still equals `HEAD` and the copy is brokkr's
untouched install over it.

## cargo_env

The `[cargo_env]` table sets environment variables computed per cargo
invocation. Each entry names a variable and a shell command:

```toml
[cargo_env]
BA_SOURCE_IDENTITY = "python3 scripts/source_identity.py"
```

Before a cargo invocation that can run a build script, brokkr runs each
applicable command and sets its trimmed stdout on cargo as the variable. A launch
probe reuses the environment from its build (see How a program is launched
in `brokkr man run`). The table is for a build script
whose real input cargo can't watch through mtimes, such as a content-exact
source identity. The build script declares
`cargo::rerun-if-env-changed=NAME` instead of rerunning on every build. A
rerun build script dirties its own package, so the difference is every
consumer recompiling on every cargo invocation, against recompiling only when
the value changes. A plain `cargo` or rust-analyzer never sets the variable,
so such a build script should keep rerunning when it is absent.

The rules for entries:

- **Per build invocation.** Each evaluation reads the inputs at that
  point in time. An edit between builds changes what the second gets.
  Detecting an edit during a build is the command's job.
- **What counts.** Every cargo brokkr launches itself that may build code,
  except a launch probe or the `cargo run` that follows its captured build.
  The captured build and launching `cargo run` share one evaluation. Commands that run no build script include
  `metadata`, `clean`, `tree`, `locate-project`, `pkgid`, `version`, `help`,
  `fmt` and `package --list`. brokkr skips evaluation for Cargo's own `--version` and
  `--help`, including help for a built-in subcommand named directly, such
  as `cargo build --help`. Help passed to a program, as in
  `cargo test -- --help`, still allows a build and evaluates commands.
  A cargo run by a test, a build script or a script check's script file is
  outside this rule. A `brokkr check` lane that runs prepared binaries uses
  the value those binaries were built with.
- **Where it runs.** brokkr runs `sh -c` in cargo's launch directory,
  before cargo handles `-C`. For a `--commit` build, a relative command runs
  that tree's own script against that tree. The entries are the current
  tree's, though, so a commit older than the script has no script to run. A
  plain entry that runs it fails there, and with it every `--commit` build
  of that commit.
- **Its environment.** The command sees the caller's environment additions
  and removals and the hold capability. brokkr removes every configured name
  before evaluation, so no command reads a stale value of itself or another
  entry.
  brokkr evaluates entries in name order, independently.
- **`brokkr clippy --env NAME=VALUE` wins.** For that run brokkr skips the
  entry's command, and any removal by `if_exists`, and passes your value.
- **Where it applies.** The table form names a path that must exist for the
  entry to apply. See "Conditional entries" below.
- **Failure is fatal.** Any of these fails that cargo spawn: a non-zero exit,
  30s without finishing, more than 4 KiB of output, output that is empty,
  not UTF-8, more than one line or has a control character, or output that
  didn't close. Failure to read Cargo configuration during the conflict
  check also fails the spawn. brokkr prints the first failure once, with
  the command, directory and stderr for evaluation failures. You see this
  failure during test preparation even if brokkr defers lane diagnostics.
  brokkr checks for a recorded failure before and after preparing each cargo
  invocation that needs evaluation, and again as it spawns that cargo. The
  command exits non-zero even if a caller handled the failed build.
  `brokkr env --policies` lists the time and output limits per evaluation.
- **Build inputs, not test environment.** brokkr sets the value on cargo, so
  build scripts and rustc see it, and a test `cargo test` runs inherits it.
  The lanes that execute test binaries directly don't set it. Tests must not
  read it at runtime.
- **Refused at load:** a name that isn't an environment variable name; one
  in a namespace brokkr, cargo, rustc or the loader owns (`BROKKR_*`,
  `CARGO*`, `RUST*`, `LD_*`, `PATH`, `HOME`); a blank command; a name a
  `capture_env` pattern matches, since capture reads brokkr's own
  environment, which never has the per-invocation value; and in the table
  form a missing `command`, a blank or absolute `if_exists`, or any other
  key.
- **Refused per evaluation.** brokkr checks for a cargo config `[env]` entry
  for the name in the config chain and in each `--config` argument. The check
  follows `-C` and also reads the package's config chain for `install --path`.
  `force = true` there would replace what brokkr hands cargo, and a plain
  entry would be a second source for one input. This holds for an entry
  `if_exists` skipped too,
  since cargo would hand the build that entry's value where brokkr promised
  it absent.

**Conditional entries.** The table form adds `if_exists`, a path that must
exist for the entry to apply:

```toml
[cargo_env.BA_SOURCE_IDENTITY]
command = "python3 scripts/source_identity.py"
if_exists = "scripts/source_identity.py"
```

`if_exists` is relative to the directory the command would run in, checked
per evaluation. A directory counts; a dangling symlink doesn't. Where
nothing exists there, such as a commit from before the script arrived,
brokkr doesn't run the command. It removes the name from that cargo's
environment, inherited value included, so the build sees the variable
absent. That is the state a plain `cargo` leaves it in, which its build
scripts must handle anyway. A typo that names a missing path has the same
effect. The run log records the missing path
(`cargo_env NAME unset: PATH does not exist in DIR`), or the console when no
run log is open.

A path whose existence can't be determined fails like an evaluation.
Existence decides only whether the entry applies: a script that is there and
fails still fails. A plain string entry applies to every tree. Under
`include`, a layer that names an entry replaces it whole, so a redefined
command never inherits another layer's `if_exists`.

**Logging and scope.** brokkr writes the values to the run log, one line per
variable per evaluation
(`cargo_env NAME=value (12ms in DIR, for cargo test)`). The user-wide config
layer rejects the table: what a project's build scripts read is the
project's to say.

## deps

The optional `[deps]` table tunes the `brokkr deps` audit, which runs in any
Rust and git repo:

```toml
[deps]
workspace_dep_ignore = ["lychee", "cargo-*", "backtest"]
```

- **`workspace_dep_ignore`**: workspace-dependency names the
  unused-workspace-dep phase must not flag even when no member inherits
  them, such as dev tools or top-level members whose use cargo metadata
  can't attribute. An entry ending in `*` is a prefix match. Every entry
  must match a declared `[workspace.dependencies]` key when `brokkr deps`
  runs; brokkr refuses stale entries. See `brokkr man deps`.

## bin

The optional `[bin]` table sets shared defaults for `brokkr run` and
`brokkr install`. Both commands discover their targets from cargo metadata.
Every workspace bin target, and for `run` every executable example target,
is runnable by name with no config at all. The table curates what discovery
leaves ambiguous:

```toml
[bin]
default = "app"
install = ["app", "runner"]
debug = true
```

The keys:

- **`default`**: the bin or example name bare `brokkr run` launches. Without
  it, a sole runnable runs; several runnables print an index and exit 0.
- **`install`**: package names `brokkr install` installs, in order, via
  `cargo install --locked --path PKG_DIR`. A name listed twice installs
  twice. Without it and `install_paths`, the workspace's sole bin-carrying
  package installs; several is an error naming this key. A package with no
  bin target is a config error.
- **`install_paths`**: globs over workspace members' package directories,
  relative to the cargo workspace root, as `[[dependency_rule]]`
  `from_paths` takes them (`brokkr man conventions dependency_rule`). Every
  bin-carrying member they select installs after the `install` names, once
  each, ordered by directory, and members without a bin target are left out.
  A glob that selects no member, or only members without a bin target, is
  an error, so a new binary under `bins/` installs with no edit and a typo
  can't install nothing.
- **`install_except`**: package names removed from what `install` and
  `install_paths` select, every occurrence. Each must name a selected
  package, and something must remain. It needs `install` or
  `install_paths`, since the sole-bin fallback has nothing to narrow.
- **`debug`**: default both commands to the dev profile (`cargo run`
  without `--release`, `cargo install --debug`). Unset means release for
  both, matching `brokkr test`. CLI `--debug`, `--release` and `--profile`
  (mutually exclusive) override in either direction.
- **`profile`**: the cargo profile both commands default to, by name:
  `"dev"`, `"release"`, or a custom `[profile.NAME]` from the workspace's
  `Cargo.toml` (`cargo run --profile NAME`, `cargo install --profile NAME`).
  See "profile" below.
- **`install_profile`**: the profile `brokkr install` alone defaults to,
  named as `profile` takes it. It wins over `profile` and `debug` for
  `install`, which follows them when it is unset. `run`, `serve` and
  `build` never read it, so `debug = true` with `install_profile =
  "release"` develops on dev and deploys release with no flag to remember.
- **`install_feature_check`**: when `brokkr check` compiles the selected
  packages' bins, each package resolved alone, in place of the check of every
  member. See "install_feature_check" below.
- **`bootstrap_cargo_front`**: set this to `true` to install `brokkr-cargo`
  first from a separate workspace in `cargo-front/`. Defaults to `false`.
  See `brokkr man run install`.
- **`install_enabled`**: `false` in the composed config turns `brokkr
  install` off for the project: it refuses before building, and `install
  --names` lists nothing. Unset or `true` changes nothing, and a
  higher-precedence include or the project file can override an included
  `false` (see `include` above). The selection keys stay valid
  beside it, and `check` still reads them (`brokkr man run install`).

**profile.** `profile` wins over `debug` when both are set, with a warning,
since `include` composition can leave both set from different layers.
`"release"` or `"dev"` here overrides an inherited custom one. brokkr refuses
at load names cargo or brokkr owns under the target directory: `debug`,
`test`, `bench`, `doc`, `build`, `package`, `tmp`, `verify` and
`brokkr-worktrees`. brokkr's isolated caches live in
`TARGET/.brokkr-targets/` under dot-led names no profile can take, so the
`rustflags-`, `unify-` and `fixture-` prefixes earlier versions refused are
ordinary profile names. cargo checks that the profile exists when it builds.

**install_feature_check.** The values are `"off"`, `"gate"` and `"always"`;
`"gate"` means only under a `certifies = "complete"` profile. Without the key,
`brokkr check` checks every member instead (`brokkr man config member_check`).
Each package is resolved alone, as `cargo install` does it, without the
features sibling workspace members contribute. The check runs at
the install profile, or release for a custom one: the check runs under dev
or release only, and the feature resolve it verifies doesn't depend on the
profile. If you set `install_feature_check`, supply a nonempty `install` or
`install_paths` list. This is the member-check phase over the install set. A
`[member_check]` table supersedes it, and setting both is a load error. See
`brokkr man test-lanes member_check`.

## program

Each `[program.NAME]` table declares a named invocation for `brokkr run NAME`.
`brokkr serve NAME` resolves programs the same way, with at most one
`with` target, and runs them in the background; a stack's serve member
takes every `with` target. The name must be a nonempty word without a leading hyphen. Cargo programs
set `bin` to the name of a bin or executable example. `args` is an
optional list of fixed leading arguments. Each string is one argument.

pbfhogg's verifier always takes a pbfhogg peer. piners' corpus alias
prepends `run` and builds the corpus and harness with the corpus profile.

```toml
[program.verify]
bin = "pbfhogg-verify"
with = ["pbfhogg"]

[program.corpus]
bin = "corpus"
args = ["run"]

[program.corpus.command.run]
profile = "corpus"
with = ["corpus-harness"]
```

For a Cargo program, `profile` can name any profile allowed by `[bin] profile`.
The other build settings take lists of strings.

- **`with`** lists distinct Cargo targets in build order. brokkr resolves
  each target in the workspace where it builds.
- **`features`** adds each value as a separate `--features` argument.
- **`rustflags`** appends rustc arguments after Cargo's effective flags.
  Each string is one token, even when it contains spaces.

A `[program.NAME.command.SUB]` table can replace any of these fields or
`profile`. brokkr matches `SUB` against the first argument after prepending
`args`. Omit a field to inherit it or set a list to `[]` to clear it.

For example, `brokkr run memcheck --probe ID` builds the instrument with
view auditing and a CPU setting that Valgrind can decode. See
`brokkr man run programs` for how command-line flags combine with these
settings.

```toml
[program.memcheck]
bin = "jit-diff"
args = ["--memcheck"]
features = ["piners-harness/view-audit"]
rustflags = ["-Ctarget-cpu=x86-64-v3"]
```

The elivagar devkit needs its peer when it runs `tilegen`.

```toml
[program.devkit]
bin = "elivagar-devkit"

[program.devkit.command.tilegen]
with = ["elivagar"]
```

To run an external executable, set `command` to an argv list with a
nonblank executable first. The list's remaining elements are fixed
arguments, followed by any `args` and then the arguments from the
invocation. brokkr resolves executables and paths when the command runs.
The following entry runs the oracle script from the project root.

```toml
[program.earcut-oracle]
command = ["node", "scripts/validate/earcut-oracle.mjs"]
```

A command entry accepts `args`. Only Cargo programs accept `bin`, `profile`,
`with`, `features`, `rustflags` and `command.SUB`. A top-level `program`
table that is also valid as a legacy hostname table is read as a host.
For example, a nonempty `[program.tilegen]` table on its own has that
shape. Use a different program name in that case. See `brokkr man run
programs`.

## stack

Each `[stack.NAME.MEMBER]` table declares one member of development stack
`NAME`, which `brokkr stack up NAME` brings up (`brokkr man stack`). A member
runs a `[program.NAME]` entry, either as a serve that stays up or as a once
step that must exit successfully. natle's stack, cut down, runs a layout
step, a mail mock with ready text, a daemon restarted with the mock and a
backfill step after the daemon:

```toml
[stack.dev.layout]
program = "layout"
kind = "once"
args = ["dev"]

[stack.dev.mail-mock]
program = "mail-mock"
kind = "serve"
after = ["layout"]
ready = "readiness sentinel written"

[stack.dev.actionsd]
program = "actionsd"
kind = "serve"
restarts_with = ["mail-mock"]
env = { SVG_RENDERER = "{peer:natle-svg}" }

[stack.dev.backfill]
program = "mailsource"
kind = "once"
args = ["once"]
after = ["actionsd"]
```

A member takes these keys:

- **`program`**: required. The `[program.NAME]` entry it runs. Several
  members may run one program with different args.
- **`kind`**: required, `serve` or `once`.
- **`args`**: arguments after the program's own `args`. The program's
  `command.SUB` is chosen from the two lists together, as written.
- **`env`**: variables added to the member's environment and its peers'.
  A key starting with `BROKKR_` is refused.
- **`env_private`**: names of variables only this member and its peers may
  receive. They are filtered out of every other member's launch, serve or
  once step, and their peers', and no serve member's supervisor process
  carries them. The owner's own launch follows the usual rules (the
  environment its Cargo probe recorded, or the invoking one for a command
  program, then its `env`). A credential one member needs then reaches that
  member alone:

  ```toml
  [stack.dev.runner]
  program = "runner"
  kind = "serve"
  optional = true
  env_private = ["CLAUDE_CODE_OAUTH_TOKEN"]
  ```

  Export the token in the shell that runs `brokkr stack start dev runner`:
  each launch is built by the command that makes it, so the shell `up` ran
  in doesn't matter for a member `start` launches. A name may have one owner in its stack, no other
  member's `env` may set it, and a `BROKKR_` name or a jobserver variable
  (`MAKEFLAGS`, `MFLAGS`, `CARGO_MAKEFLAGS`) is refused. Adding or moving a
  claim changes the stack's declaration, so a running stack picks it up
  only when restarted whole.
- **`after`**: members this one starts after. A once step must have exited
  0, a serve with `ready` must be ready, any other serve started.
- **`ready`**, **`ready_timeout`**, **`grace`**: serve only, as `--ready`,
  `--ready-timeout` and `--grace` for `brokkr serve`, with the same defaults.
  `ready_timeout` requires `ready`.
- **`kill_mode`**: serve only, `"group"` (the default) or `"mixed"`, as
  `--kill-mode` for `brokkr serve`: `mixed` sends a stop's first SIGTERM
  to the server alone, so children it drains keep running until it exits
  or the grace ends (`brokkr man serve`).
- **`restarts_with`**: serve only, and naming serves only. Restarting or
  stopping a named member restarts or stops this one too, transitively. It
  implies `after`.
- **`optional`**: serve only, default `false`. The member stays off until
  `brokkr stack start NAME MEMBER` turns it on; a startup reserves its name
  but doesn't build or launch it, and a heal leaves it alone. It may take
  `after`, but not `restarts_with`, and no member may name it in `after` or
  `restarts_with`. A watcher that takes queued work as soon as it runs is
  the case it is for:

  ```toml
  [stack.dev.runner]
  program = "runner"
  kind = "serve"
  args = ["watch"]
  after = ["actionsd"]
  optional = true
  ```

The member name is the serve's name, so `[stack.dev.actionsd]` serves as
`actionsd` in its project. Stack and member names are 1 to 64 ASCII
letters, digits, `-` or `_`, not starting with `-`. Two stacks may name the
same serve; whichever is up holds it (`brokkr man serve`).

`{peer:TARGET}` in a member's `args` or `env` values expands to the path of
the stable copy of peer `TARGET`, which must be a `with` target of the
program as this member selects it. The copy lasts as long as the serve
generation, or the stack instance for a once step, so a generated config
can name it. Other braces are plain text, but there is no escape for a
literal `{peer:`. A template in the program's own `args` or `command` stays
literal.

These are load errors: an unknown key, a key the member's kind doesn't
take, a missing program, an `after` or `restarts_with` naming a member that
doesn't exist or itself, `restarts_with` naming a once step, `optional =
true` on a once step or with a nonempty `restarts_with`, `after` or
`restarts_with` naming an optional member, a cycle
through `after` and `restarts_with` (the error names it), and a
`{peer:TARGET}` that is unclosed or names no selected peer, and the
`env_private` refusals above. `stack` is reserved: there is no
host section of that name.

## install

The optional `[[install]]` array lists post-install steps `brokkr install`
runs, in order, after every package installed:

```toml
[[install]]
name = "claude-mod"
copy = { from = "mod/orchestrate", to = "~/.claude/skills/orchestrate" }

[[install]]
name = "completions"
run = { command = "orchestrate completions zsh > ~/.zfunc/_orchestrate" }
```

Each entry has these keys:

- **`name`**: required and unique. It names the step in output and errors,
  and an including file reusing it replaces the included entry.
- **One action key**, each holding its own table:
  - `copy`: `from` (relative, inside the project root) and `to` (absolute,
    or starting with `~/`). Neither may hold an empty, `.` or `..` component
    or a trailing slash. Unknown fields are refused.
  - `run`: `command`, run as `sh -c` from the build root.

These are load errors: a blank name, a repeated name, an entry with no action
or with both, a blank `command`, and a `from` or `to` breaking the rules
above. Like `lint_sweep`, the key is claimed only as an array: an `[install]`
table is still a hostname section. The user-wide layer can't declare steps.
What the steps do (exclusive ownership of a copy destination, the ownership
check, atomic replacement and crash recovery) is in `brokkr man run install`.

## member_check

The optional `[member_check]` table configures the phase that compiles every
workspace member's production targets, each member resolved alone. It finds a
member that compiles only because a sibling enables a feature for it:

```toml
[member_check]
when = "always"
targets = ["lib", "bins"]
profile = "dev"
skip = [{ package = "xtask", reason = "tooling, never installed" }]
```

`when` is `"off"`, `"gate"` or `"always"` (the default). `targets` defaults
to `["lib", "bins"]` and takes any non-empty subset of `lib` and `bins`.
`profile` is `"dev"` (the default) or `"release"`.

A project with `[[check]]` entries doesn't need the table: every check then
runs the phase with these defaults. To turn it off, set `when = "off"`.
`[bin] install_feature_check` narrows it to the install packages
(`brokkr man config bin`), and is a load error beside the table. The semantics,
refusals and what a green run claims are in
`brokkr man test-lanes member_check`.

## lints

The optional `[lints]` table holds lint suppressions, applied to every phase
that compiles: `brokkr check`'s clippy phase and test phase, and
`brokkr clippy`.

```toml
[lints]
allow = ["clippy::unused_async_trait_impl"]
allow_exact = ["clippy::unused_async_trait_impl@crates/system/src/kernel.rs"]
```

"Every phase that compiles" is the literal rule. It includes the parts of a
phase that aren't obvious: the sweep pre-builds and the `prepare` phase's test
builds (each lane's and each shape's universe). Anything that invokes the
compiler fails on a lint the project's `-Dwarnings` promotes to an error,
whether or not brokkr would have read its diagnostics.

The table may also be spelled `[clippy]`. The two are a true alias: if both
are present brokkr unions their lists, so neither silently shadows the
other.

The keys:

- **`allow`**: lint names suppressed on every sweep. See "allow" below.
- **`allow_exact`**: sited suppressions in the `"lint@path"` form. See
  "allow_exact" below.

**allow.** The clippy phase appends `-A LINT` after `--cap-lints=warn`. The
test phase has no rustc passthrough of its own and routes them through
cargo's rustflags (see "In the test phase" below). `allow` is the escape
hatch for driving a foreign checkout under `disable_toolchain`. There the
host's newer compiler surfaces lints the project's pinned-toolchain CI can't
see, and a `-Dwarnings` in the project's `.cargo/config.toml` turns each into
a hard compile error.

Entries are bare lint names, `clippy::`-qualified or plain rustc names.
brokkr rejects a leading `-` or embedded whitespace at parse time. Each phase
announces the allowed lints at the start of every run.

A known limit in the clippy phase: a site with its own lint-level attribute
can defeat the injected `-A`. On clippy 1.98, an `expect` attribute for a
sibling lint let the allowed lint through at error severity despite `-A` and
`--cap-lints=warn`. See `brokkr man check` for the full shape.

**allow_exact.** `allow_exact` is the remedy for that known limit. A
matching diagnostic has the same lint (the `clippy::` qualifier is optional)
and the same build-root-relative file, copied from the failing diagnostic's
location. brokkr drops matching diagnostics at its JSON ingestion, after the
compiler has spoken, so no attribute at the site can defeat them.

An entry covers one lint in one file: every occurrence in that file, but
never workspace-wide. brokkr injects no `-A`, so other sites of the same lint
still fail. brokkr announces the entries up front, grouped by lint with a
file count; a lint with one site keeps its path. An entry that suppressed
nothing draws a stale notice, reported per entry, since that is the part you
have to act on. An entry whose path is absent suppresses nothing, and
`brokkr check --audit` names it without a build.

Parse-time rejection mirrors `allow`, plus the `@` split: exactly one `@`,
non-empty halves, no whitespace, and a relative path. brokkr rejects
absolute paths. See `brokkr man check`.

**The file scoping is clippy-phase only.** A lint that fails a build fails
it during compilation, before any diagnostic reaches brokkr to be filtered,
and `-A` has no path-scoped form. So in the test phase each entry contributes
its lint name build-wide, and the run says so on its notice line. The narrow
guarantee still holds everywhere brokkr can enforce it, and the entry still
fixes the build failure it was written for.

**In the test phase.** brokkr injects only rustc's own lints: `clippy::`,
`rustdoc::` and `cargo::` names never reach a build. Each injected allow
changes every unit's fingerprint, so a lint the project can allow in its
manifest's `[lints]` is better allowed there. brokkr adds the `-A` flags to
whichever rustflags source cargo already uses. Starting an environment
source would discard the project's config flags. The run log gives each
distinct lint destination as the test phase reaches lanes. With target flags, Cargo reads matching cfg keys in
table-name order. Brokkr appends to the final matching cfg key when every
target shares it and the key accepts an array. A later matching cfg key can
override an allow added at the fallback `cfg(all())` key.

A run using the fallback key might log:

```text
test: allowing deprecated via --config target."cfg(all())".rustflags ([lints])
```

Don't use `[[check]] rustflags` to carry a lint allow; it gives the sweep
builds of its own.
