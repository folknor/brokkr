# brokkr clean

`brokkr clean` removes the scratch and temporary files a brokkr project
accumulates. Run it from a project with `brokkr.toml`. What it finds depends
on the project. This page states the ownership rule, how the freed space is
reported, what clean never removes, what it leaves alone, what a routine clean
removes, and how to preview or widen the sweep.

The command takes these flags:

```text
brokkr clean [--worktrees] [--cargo [PKG]] [--all] [--all-projects] [--dry-run]
```

A clean takes the brokkr lock, and waits ahead of the other queued commands
(`brokkr man hygiene queue`). With `--dry-run` it takes no lock.
If a command under a different brokkr lock uses the same build store,
brokkr refuses to clean that store. Wait for that command to finish or
run both commands with the same `HOME`.

## Disk gate

Brokkr checks capacity before writes with planned destinations. It
refuses when a checked filesystem has less than 5% of its byte capacity
available to the caller or reports zero available inodes.

Before compilation, brokkr asks Cargo where the prepared command writes
its target files and intermediates. The probe uses the command's Cargo
config and environment. This covers validation lanes, benchmark builds
and isolated `--commit` builds. When `install` uses a package directory
other than Cargo's working directory, brokkr checks a target directory
set by `CARGO_TARGET_DIR` and warns that Cargo's full build layout is
unknown.

Worktree cuts check the slot parent and Git's registration directory.
Slot setup checks space before creating the isolated target directory or
adding links to the slot. Brokkr also checks script-bench iteration storage,
bench build-cache staging, executable snapshots and Criterion baseline
staging. `install` checks the default publication root or
`CARGO_INSTALL_ROOT`, and warns if the root is left to Cargo config. Copy
steps check the staging parent and registry.

Build scripts, shell commands and Git hooks and filters can choose their
own output paths while they run. Capacity checks cover the directories
brokkr knows before starting them. Routine project state such as logs and
history uses space warnings. `clean`, `env` and `fstrim` can run on a
full disk.

Brokkr follows symlinks and checks the nearest existing ancestor of a
directory it will create. If brokkr cannot determine a destination or
read its free bytes, it warns and allows work to proceed based on the
observations it has. Filesystems without a usable inode total are
checked for bytes alone. The gate uses current filesystem figures.
Write sizes and quotas the filesystem does not report remain unknown.

`brokkr env` shows free space for configured paths. Its data, scratch and
host target rows can differ from the destinations a build uses.

## Ownership

`clean` identifies candidates by designated directories, ownership
markers, and exact names constructed from configuration. For example,
the exact match for dataset `foo` leaves dataset `foo-bar`'s files alone.
If an isolated target, library run, worktree, serve generation or litehtml
script cache listing is partial, clean names the first failure and uses the
entries it can confirm. A serve generation whose registry entry can't be read
is never confirmed retired, so it stays. A missing directory is normal.

Clean never removes a configured dataset input. Every path the routine
sweep would remove from scratch, the data dir, `.brokkr/` or the litehtml
cache is first held against every dataset entry the host configures:
`pbf`, `osc`, `pmtiles`, `polygon`, each snapshot's `pbf` and `osc`, and
the plain `path`. A candidate that is the file or directory an input
reaches, holds one, or lies inside a directory input is kept and named.
Clean keeps symlinks inside a directory input, including dangling links.
Clean compares file identity, so a symlinked spelling or a case-folding
filesystem doesn't hide the overlap. The rule protects the input's data,
not its spelling: a dataset path that routes through a directory clean
removes, with `..` or a link inside it, can lose that route. A bind mount
between the two is outside the rule. An existing input clean cannot
inspect keeps every candidate, with one warning. The worktree purge,
isolated targets, `--cargo`, store maintenance, lease reclamation and the
retirement of ended serve generations' registry entries have their own
ownership rules and are not checked against inputs.

Each step runs on its own. A path clean fails to remove is named and the
rest of the clean goes on; the command then exits with an error counting
the failures. An interrupt stops it before the next removal.

When brokkr removes a directory tree it doesn't cross a mount. A directory
that is itself a mount point is kept and named. One with a mount point inside
is kept too, though the rest of its contents can already be gone. Removing a
directory tree needs Linux 5.6 or later. Git and Cargo follow their own rules
for what they remove.

## Space freed

Clean reports the space it freed, even if some steps failed. It leaves
out isolated targets because brokkr deletes their contents after reporting
the result. If only those targets went, clean reports their count alone.

```text
[run]     freed about 6.7G
```

The figure covers the whole command: store maintenance, lease reclamation,
the routine clean and the `--worktrees` purge. It counts the disk blocks of
each removed file and directory, with these limits:

- **Hard links**: a file counts once, when its last link goes.
- **Files in use**: a removed file that a process still runs or has open is
  counted, but its blocks stay allocated until the last use ends. Blocks
  shared by a reflink or a filesystem snapshot are counted too. `df` can show
  less than clean reports for either reason.
- **Bookkeeping**: brokkr's own lease records, unpublished serve files and
  Git's worktree registrations are left out.
- **Worktrees**: Git removes a registered worktree's checkout, so clean
  measures the checkout before and after. If either reading is incomplete, the
  line adds `(some worktree removals could not be measured)`.

With `--cargo`, Cargo's figure follows separately, since Cargo adds up file
lengths and not disk blocks:

```text
[run]     freed about 6.7G, plus 1.3G by Cargo's count
```

It is the sum of the rounded size each pass printed; a pass that printed only
a file count freed nothing. `(incomplete)` follows when a pass failed or its
summary was missing or unreadable, and the line says
`Cargo removal size unknown` when no pass did.

An interrupted clean and `--dry-run` print no figure.

## Kept stores

No flag combination removes the measurement stores:

| store | why |
| --- | --- |
| `.brokkr/results.db`, `.brokkr/sidecar.db` | the retired typed history, which brokkr no longer reads; its runs are in the bench store as `legacy-` benches (`brokkr man results legacy-history`). Delete the files by hand once you have archived them |
| `.brokkr/check-runtime.db` | the wall time timeline and baseline samples `brokkr check-history` reads |
| `.brokkr/litehtml-references/` | published Chrome references |
| `.brokkr/litehtml-visual.db` | litehtml visual runs, results, and approvals |
| `.brokkr/sluggrs-visual.db` | sluggrs visual runs, results, and approvals |
| `$XDG_DATA_HOME/brokkr/history.db` | global command history |
| `$XDG_DATA_HOME/brokkr/bench.db` | every attempted script-bench run, all projects |
| `.brokkr/ratatoskr/` | what brokkr's retired ratatoskr commands left, `gate.db` included; clean never names anything under it |
| `.brokkr/library-certifications/` | certification records an older brokkr's library verification wrote; small, and nothing writes them now |
| `.brokkr/bench/` | `brokkr crit`'s criterion baselines and their environment stamps |
| `$XDG_DATA_HOME/brokkr/sidecar-backups/` | backup copies of sidecar.db the retired typed commands made; nothing reads or writes them |

`brokkr crit` keeps its baselines in `.brokkr/bench/` rather than
criterion's default `target/criterion`, so neither `brokkr clean` nor your
own `cargo clean` can reach them.

## Unswept state

No flag removes these either. The table says what keeps each in check, where
anything does:

| state | what limits it |
| --- | --- |
| `.brokkr/check-logs/` | see "Run log" in `brokkr man check` for the count and byte limits |
| `.brokkr/accounting/` | each new accounting run prunes recognized runs to at most ten directories and 512 MiB, best effort. The budget reserves a directory and the full byte allowance for the current run |
| `$XDG_DATA_HOME/brokkr/history.db` | command history grows without pruning |
| `$XDG_DATA_HOME/brokkr/bench.db` | nothing: every attempted run with its evidence, never pruned |
| `SCRATCH/bench-iterations/` | each script-bench iteration's directory goes with its lease, at its end or, after a crash, once nothing holding its reservation runs; the empty container stays |
| `$XDG_DATA_HOME/brokkr/sidecar-backups/` | nothing: up to three whole copies of each project root's sidecar.db, in a directory per root whose `origin` file names it, plus the kind-keyed `KIND-sidecar.db`, `.1` and `.2` at the top level; never read or written, never pruned; delete by hand |
| `~/.brokkr/repairs/` | one backup per file a `brokkr check` was rewriting when it was interrupted. The next one in that checkout recovers the file and removes its backup, or names a backup to reconcile by hand (`brokkr man check gremlins`) |
| `.brokkr/hash_cache`, `hash_cache.lock` | a save keeps at most 4096 entries and 1 MiB, newest records first. A run that only hits the cache does not save |
| `.brokkr/pbfhogg-capabilities` | not read or written; safe to delete |
| `.brokkr/worktrees.toml` | cutting a new `--commit` worktree drops the vanished records of that checkout only; nothing else does |
| `.brokkr/parallel-timings.toml` | each parallel sweep's write drops test records unobserved for 30 days, and a binary or entry left empty; safe to delete, at the cost of estimated allocations until the tests run again |
| `.brokkr/.sidecar.lock`, `.gitignore` | one small file each. The lock is obsolete. Marker setup publishes a complete file, keeps any existing marker, and warns if `.brokkr` is a symlink |

`.brokkr` and every directory brokkr keeps below it must be real
directories. A writer refuses a symlink anywhere on that chain rather than
write through it. A writable open of a visual store refuses its database,
`-journal`, `-wal` or `-shm` file when that is a symlink, a hard link or not a
regular file; move the entry aside. With a symlinked `.brokkr`, `brokkr clean` leaves brokkr's
own stores there alone and warns. Scratch configured under `.brokkr` is still
cleaned by its configured path. To put the state on another disk, bind-mount
it.

Some files exist only while their writer runs, and a writer killed with
SIGKILL leaves them behind. Only commands that hold the brokkr lock make
them:

- `~/.brokkr/harness/PID-NANOS-N/`, a session of the retired test runner
- `.brokkr/nextest-synth.PID-N.toml` and
  `.brokkr/nextest-sweep-env.PID-N.toml`, one private config file per
  nextest-lane read
- Interrupted build ledger writes in `.brokkr/build-ledger/`, both
  `.DIGEST.json.tmp-PID-N` and `DIGEST.tmp-PID`. Published records stay.
- `.brokkr/artifacts/.staging-PID-N`, a `brokkr build` snapshot's partial
  copy. Older names with a file name in place of `N` are also removed.
- `~/.brokkr/launch/plans/` and `~/.brokkr/launch/probes/` entries, a
  launch's plan, receipt and probe record (`brokkr man run`). A probe record
  holds the environment cargo recorded.
- `~/.brokkr/launch/peers/TOKEN/`, the foreground launcher for `run --with`
- `.brokkr/artifacts/DIGEST/.brokkr-launch/` and `.brokkr-peer/`, the
  earlier foreground launcher layout in the selected project

Dispatch removes these entries when it next takes a fresh global hold,
before it calls the command handler. The sweep skips symlinked snapshot
directories and reports how many entries it removed. If a scan fails,
brokkr recovers reachable entries. An explicit clean warns with the first
failed path. Other commands record it in the run log.

On a fresh hold, an explicit clean also prunes obsolete digest directories
from `~/.brokkr/launch/helper/`. It keeps the digest of the helper it embeds.
Helper lookup removes interrupted staging copies in the writable helper
cache. See [dry-run](#dry-run) for the preview of the maintenance sweep.

The same hold also moves aside `brokkr build` snapshots that have expired
(`brokkr man run build`), as `.brokkr/artifacts/.expired-TOKEN/`, and deletes
them once the lock is released.

Nothing sweeps these, and they can accumulate:

- `.NAME.tmp-PID-N` beside a file brokkr replaces atomically (the hash
  cache, `worktrees.toml` and others), removed once the replacement is
  published. Writers use different locks, so clean's lock alone cannot
  establish ownership of the staging files.
- `.brokkr/.gitignore.tmp-PID-TOKEN`, a staged self-ignore marker.
  Marker setup removes its staging file when it finishes.
- `.brokkr/hotpath-report.json`, at most one: each hotpath capture removes
  it before and after the run.

## Routine clean

Bare `brokkr clean` removes the following paths after store maintenance.
The first two need Cargo's resolved target directory; when Cargo can't
resolve it, for example under a broken manifest, clean says so, skips
those two and still runs the rest:

- **Verify output**: `TARGET/verify`, the output a pbfhogg verify of an older
  brokkr left, under the current cargo-resolved target root, where it wrote.
  A host `target` plays no part.
- **Isolated targets**: clean removes this checkout's marked caches under
  `TARGET/.brokkr-targets/`. The owner is the canonical build root, even
  when two projects use the same rustflags or project name. Clean also
  removes abandoned caches as described under [all-projects](#all-projects).
  It names and keeps other checkouts' remaining caches. A `--commit` bench's cache
  sits under its worktree target, which `--worktrees` can purge.
- **Leases**: in every project, first. Clean reclaims free leases in the
  launch lease store with the private resources their records establish and
  reports how many it reclaimed. A held borrow keeps its script-bench
  iteration. Clean warns when it cannot finish reclamation, including when
  a free lease has an unreadable record or its private tree has a nested mount.
  Script-bench iterations live under
  `bench-iterations/` under the host's scratch, which clean never removes by
  name.
- **Scratch**: its shape differs per project, as described after this list.
- **Sidecar marker FIFOs**: legacy entries in `.brokkr/`, which measured
  runs now keep with their iteration lease. Clean removes a legacy FIFO
  only when it matches `.sidecar-TOKEN.fifo` and probing it confirms there
  is no reader. An incomplete scan warns once and clean still removes the
  abandoned FIFOs it confirmed.
- **Elivagar**: nothing. elivagar-devkit's own clean removes what brokkr
  swept for it before (scratch, `tilegen_tmp`, `corpus-calibrands/`, the
  corpus-sort spill directories and the tilegen archive store).
- **Piners**: nothing. The in-tree corpus tool's own `clean` removes the run
  directories under `.brokkr/piners/corpus/`.
- **Run-artefact trees**: described after this list.
- **Litehtml Node script cache** under `$XDG_CACHE_HOME/brokkr/litehtml-prepare/`.
  Clean removes obsolete bundles and superseded runtimes. It keeps the
  last verified runtime of the current bundle and the shared pnpm store.

Scratch removal differs per project:

- **Nidhogg**: clean removes the `run-ingest-output/`,
  `bench-ingest-output/` and `hotpath-ingest-output/` directories the
  retired nidhogg commands left in scratch. These removals go through the
  reservation gate, since a configured directory can enclose a script-bench
  iteration a surviving child still holds; clean names and keeps such a
  directory.
- **Pbfhogg outputs**: clean removes the retired commands' known
  bench and hotpath PBF, OSC and diff text outputs, `multi-extract/`, the
  `geocode-DATASET/` dirs for configured datasets, and merged-PBF cache
  names constructed from configured PBF and OSC entries. If a dataset name
  or OSC key puts a slash or NUL in the output name, clean warns and skips
  that output. Other pbfhogg scratch files survive.
- **Pbfhogg gate**: removals of pbfhogg's leftover verify output and scratch
  go through the reservation gate. Clean names, keeps and skips a path a
  reserved child still uses while the rest of the clean goes on, and never
  removes a tree holding a `.pbfhogg-backup-*`.
- **Pbfhogg staging**: clean removes the fixed-name `.brokkr-pbfhogg/`
  directories an older brokkr left in scratch and the data dir, where a
  killed child's staging can be a whole PBF.
- **Library runs**: the run directories a failed run of the retired
  `brokkr library` kept (`SCRATCH/library/SCENARIO/run-N/`) each go through
  the gate, so one an orphaned harness still holds stays. Only the names
  that command made are taken: `run-N` with `N` a positive number written
  without leading zeros, under a scenario name that doesn't start with a
  dot. `SCRATCH/library` itself must be a real directory, not a link. A
  scenario directory goes when the clean has just emptied it of runs; one
  that was empty already stays. The brokkr lock clean holds is what
  protects a live run between its launches.

`brokkr build` snapshots stay until they expire (`brokkr man run build`).

Clean removes these run-artefact trees directly under the global lock:

- `.brokkr/test-hung/`
- for litehtml, `.brokkr/litehtml-runs/`, `.brokkr/prepare-cache/` and retired
  capture staging in `.brokkr/litehtml-capture/`
- for sluggrs, `.brokkr/sluggrs-runs/`

Run `brokkr visual` again if you need to approve a sluggrs render after
clean removes its output.

For pbfhogg, clean also removes the leftover `.brokkr/verify-reference/`
cache through the reservation gate.

When brokkr writes a new hung-test snapshot, it keeps the newest 16
completed snapshots, ranked by their `evidence.txt` modification time, and
removes older ones, best effort. The new snapshot is always spared.
Unrecognized and incomplete entries stay until a clean removes the tree.

Clean also removes retired generations under `.brokkr/serve/`, including
their logs. Starting a new serve sweeps retired generations of that name.

If persistent worktrees exist, a routine clean names them and points at
`--worktrees` rather than removing them. A routine clean that finds nothing
prints `nothing to clean` after complete scans and when neither maintenance
nor a cargo sweep has reported removals. It doesn't print that when it
retired another project's ended serve or reclaimed a lease along the way.

An incomplete maintenance scan reports the number of directory and entry
failures, with the operation, path and cause of the first failure.

## After an interrupt

No clean runs after an interrupted command (Ctrl-C, `brokkr kill`). A sweep
there would run after the command released the brokkr lock, while another
brokkr may already be using the same paths. The routine set also holds what
runs keep on purpose for later: hung-test snapshots and caches.

A script-bench iteration's directory goes with its lease instead. Other
disposable working state an interrupted command leaves on disk sits under a
fixed name its next run clears, or goes with the next `brokkr clean`. What a
stop records on purpose stays: the partial sidecar data under `dirty`, the
history entry, and every retained diagnostic above.

## cargo

`--cargo [PKG]` also runs `cargo clean -p`, wiping first-party build
artifacts while keeping dependency caches. With no `PKG` it selects every
workspace member from `cargo metadata`, by full package ID; with `PKG` it
cleans just that package. A workspace with no members skips the sweep.
Selecting members needs Cargo 1.77 or newer, whose metadata reports package
ID specs; older IDs are refused.

In the build store, brokkr matches a bare package name only against
workspace members. A full package ID selects that ID. Brokkr removes their
units in every profile and for every target, with their programs and
documentation. It settles interrupted builds before selecting units and
refuses while a build is using them. If the store refuses or fails, brokkr
skips every Cargo pass and continues the routine clean.

Cargo cleans one profile layout per invocation, so brokkr runs one pass per
profile and target, all in Cargo's resolved target and build directories.
The profiles are Cargo's selected one (`build.profile` or
`CARGO_BUILD_PROFILE`, else `dev`), `dev`, `release`, and each custom
`[profile.NAME]` table in the workspace manifest or the Cargo config chain;
`test` and `bench` share the `dev` and `release` layouts. Each runs once with
Cargo's default target selection and once per `target` a `[[check]]` or
`[[lint_sweep]]` entry names, resolved as the sweep resolves it, under its
own `env` and that of each `[test.profiles]` profile running it. Those are
the only selectors brokkr passes, so a layout none of them names survives:
a profile removed since the build, or defined only through `CARGO_PROFILE_*`
variables and not selected, a triple neither a sweep nor `build.target` names, or the
native layout while `build.target` selects another.

Cargo removes files by package and target name, so a dependency sharing a
member's name loses its artifacts too and rebuilds. A failed pass doesn't
stop the others or the rest of the clean: each is reported, the routine
clean runs, and brokkr exits nonzero. A custom profile table Cargo cannot
resolve in this workspace, such as a user-wide one inheriting from a profile
defined elsewhere, fails its pass the same way.

Brokkr claims Cargo's resolved target and intermediate build directories
for the duration of `cargo clean`. It skips the Cargo sweep if either
directory overlaps an active reservation or if brokkr cannot resolve the
destinations. The rest of `brokkr clean` still runs.

This is the fix for stale incremental build state: phantom undefined
`anon.*.llvm.*` symbols at link time, or a confident false `E0599` from a
`-p`-scoped build that another shape compiles fine. A bare `--cargo` reaches
every member; naming the failing package narrows the sweep to it. See `brokkr man test-lanes build-errors`.

## Retired flags

`--archives` and `--keep` belonged to elivagar's archive pruning, which
elivagar-devkit's clean now does. brokkr refuses both flags with a message
saying so, rather than parsing and ignoring them.

## worktrees

`--worktrees` purges persistent `--commit` worktrees for this checkout.
Clean checks the current and earlier checkout keys under
`~/.brokkr/worktrees/`, so slots keep their existing paths and remain
eligible for purge. Each slot's isolated target dir is
`TARGET/brokkr-worktrees/CHECKOUT_KEY/SLOT_ID`. Clean removes the target
only when the slot's `.brokkr-target` link still matches the path under
Cargo's current target root. If the link points
elsewhere, clean removes the slot and keeps that destination. When the
link or Cargo's target root can't be read, clean keeps the whole slot with
a warning, since the link is the only way back to its target. Clean also
removes dependency symlinks with the slot and keeps the live checkouts.

The purge also finds sibling `.brokkr-worktree-PROJECT-SHORT_HASH`
directories next to the checkout. Clean matches the exact project prefix
followed by a Git hash or abbreviation, so checkout `foo` leaves
`foo-bar`'s worktrees in place.

Unlike retention eviction, the purge doesn't spare a worktree with
uncommitted work, or with commits that no branch or tag holds. Commit what
you need to a branch, or copy it out, first. It does
spare a slot that an outstanding `brokkr serve --commit` generation was
built in, and warns naming the serve; stop the serve, then purge again. It
also keeps, with a warning naming the reason, a worktree Git has locked, one
whose checkout entry is a symlink or not a directory, and one whose checkout
belongs to another repository or has a `.git` that doesn't show which one it
belongs to, such as a standalone repository. This covers legacy siblings too.
Under the earlier checkout key, clean leaves such a slot out of the count and
reports an ambiguous `.git` as a scan failure. Each worktree gets
one line once its fate is known: `removed worktree NAME`, or a warning that
it was kept and why.

The purge also removes checkouts left by interrupted cuts
(`brokkr man config worktree_keep`). A `git worktree add` that was killed
leaves its own lock, with the reason `initializing`, and the purge takes that
one off. It does so only where the slot records that the command never
finished. Every other lock keeps its worktree.

`--worktrees` is the explicit hammer. Cutting a new `--commit` worktree
already evicts the least-recently-used ones beyond `worktree_keep` (default
6, per host; see `brokkr man config worktree_keep`). That bound applies only
when a new worktree is created, so a project that has stopped growing never
shrinks by itself, which is what `--worktrees` is for. The bound can't
promise the disk stays clear either, since the count is per project.

Worktrees are keyed by the build root, the git repo they're cut from, even
when `brokkr.toml` sits one level up. The count names that root and reads
`removed N of M worktrees found for ROOT` whenever the two numbers differ,
so a purge that removed nothing tells you how many it found and where. An
error that stops the purge partway still reports the ones it removed. Each worktree has an isolated target
dir: about 1.3 GB apiece on the nautilus workload.

## all

`--all` is `--worktrees` plus `--cargo`: every workspace member, or just
`PKG` when `--cargo PKG` is also given. It doesn't imply `--all-projects`.

## all-projects

Use `brokkr clean --all-projects` to remove all marked isolated caches
under the current Cargo target directory. Preview the scope first with
`brokkr clean --all-projects --dry-run`.

Ordinary builds and plain clean sweep abandoned caches only in the
current target directory. A bench sweeps there before claiming its recipe.
Brokkr finishes interrupted removals, clears abandoned stages and removes
older marked caches without an owner. It also removes caches whose checkout
has disappeared or that no recipe has claimed for seven days. Reusing a
cache renews those seven days even when Cargo has nothing to compile.

A sweep checks launch reservations and active builds. It leaves busy
caches for a later command without waiting. Brokkr moves each cache aside
under the lock and deletes its contents after releasing the lock. If that
fails, brokkr warns and retries in place on a later sweep.

If another lock protects the main store, clean leaves all isolated caches
alone. Brokkr only takes names it generates. Clean keeps links and
nonempty directories without a valid marker. Inspect them before deleting
them by hand. The same applies to flat
`TARGET/rustflags-*`, `unify-*` and `fixture-*` directories with a Cargo
cache tag. A tag alone doesn't establish ownership.

Only `--all-projects` collects unused builds across checkouts in
`TARGET/.brokkr-build/`. Brokkr counts the space when it moves them aside
and deletes them after releasing the lock. Builds still enforce the
host-wide build budget (`brokkr man config build_budget`). Clean never
evicts builds to meet that budget.

## dry-run

`--dry-run` lists cleanup candidates without taking the global lock,
creating the project's `.brokkr/` directory, or recording command history.
Brokkr reads the current filesystem and counts entries that match the
maintenance sweep. Those entries can still have live writers. The preview
also counts obsolete helper digests and includes only retired serve
generations.

The preview lists each isolated target it would remove and its allocated
size. Hard links count once per target. An incomplete walk shows
`size unknown`. Like an actual clean, the preview asks `cargo metadata`
for the target directory, including workspace and Cargo config settings.
It disables automatic toolchain installation and leaves the checkout
unchanged. If Cargo can't resolve the target, the preview still lists
other candidates. It ends with an incomplete preview error and exits
nonzero.

An actual clean checks for abandoned sidecar FIFOs and decides which
maintenance entries have no writers.
It also reclaims free leases and applies reservation and backup guards.
Previewed paths can change or be kept when you run clean.
