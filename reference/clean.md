# Clean internals

This page records the rules `brokkr clean` is built on and the code that
enforces them: ownership by construction, how removals are counted, where
results live, the disk gate, store maintenance and the worktree purge. What
clean removes is in `docs/commands/clean.md`.

## Ownership by construction

`src/clean.rs` identifies candidates by designated directories, ownership
markers, and exact names constructed from configuration.

Dataset names contain hyphens, so clean constructs and compares the full
filename. Exact comparison keeps a configured dataset `foo` from claiming
files for `foo-bar`. Both geocode and merge-cache outputs must fit one
scratch filename. `ScratchName` checks the full spelling before the join.

Isolated Cargo caches are owned by record, not by name, because plain
Cargo can produce any directory name under a shared target root: a custom
profile names a direct child, and a custom target spec reached through
`RUST_TARGET_PATH` can name a nested path. `src/isolated_target.rs` keeps
them in `TARGET/.brokkr-targets/`, one dot-led leaf each, and every writer
claims its leaf before Cargo builds there. A claim publishes an absent leaf
complete with its marker and `CACHEDIR.TAG` by a no-replace rename from a
private `.claim-*` staging dir, accepts a matching marker, and refuses anything
else, an empty unmarked directory included, rather than adopting it.

The v2 marker stores the canonical build root as native path bytes after
`brokkr isolated target v2` and a newline. A final NUL distinguishes a
complete path from a partial write. The leaf name includes a 128-bit hash
of that root so equal recipes in different checkouts get separate caches.
A claim checks the full path. Clean makes the same comparison on the
pinned leaf. Only `--all-projects` selects another checkout's active
recipes.

Every sweep selects abandoned leaves. The exact v1 marker proves allocation
but no current recipe accepts it. A v2 leaf expires when its owner path
is missing or the marker's modification time is at least seven days old.
A lookup error alone doesn't establish absence. Claim renews the pinned
marker under the shared container lock. Private staging and retirement
names need no owner match or age check.

Before budget enforcement opens other stores, brokkr groups listed
isolated stores by their target base and sweeps each base once per pass.
When pruning missing stores, brokkr keeps one path per nonempty isolated
container so an interrupted rename cannot hide the last leaf.
A bench sweeps its own base before claiming the container for a recipe.
These passes leave busy caches for a later build.

Clean removes only marked leaves. It pins the leaf, renames it to a private
`.retire-*` name, checks that the renamed directory is the one it inspected,
deletes the payload, and removes the marker last, so an interrupted removal
keeps its marker and the next clean resumes it. Empty `.claim-*` and
`.retire-*` directories go by `rmdir`, which removes no data; anything
unmarked, a link, or a name brokkr does not allocate is kept and named. The
marker proves who allocated a leaf, not who wrote into it later: a build
pointed inside a marked leaf goes with it. The guarantee covers process
interruption, not power loss; a lost marker leaves a named directory, never
a wrong deletion. An outside writer in a retired leaf can leave it nonempty
without its marker, which later cleans keep and name.

Before sweeping, clean reserves the main store if it exists, even when
it has no records yet. A bench holds a shared flock on the cache container
from before publication through the build. Clean takes that flock
exclusively for the sweep. This covers the interval before a leaf has a
store. For each marked leaf, clean also takes the store admission gate
through retirement and deletion. It checks that the marker is free and
locks each attempt directory exclusively through removal. A front end
can outlive its caller or still be starting when the caller dies.
These checks work across distinct global locks, where launch reservations
alone cannot exclude a writer.

Flat `rustflags-*`, `unify-*` and `fixture-*` directories at the target
root, where older brokkrs put these caches, carry no record. Clean names the
ones holding a `CACHEDIR.TAG` as possible leftovers and removes none: a
Cargo-written tag there proves nothing either.

A name nominates a candidate; it is never the whole proof. Exact
constructed names and construction rules (the retired library's `run-N`,
a worktree's hex suffix) decide what clean lists, and the removal decides
the rest. Legacy sibling worktrees stay swept by name for that reason: the
name matches by construction, and the removal keeps a checkout of another
repository, a locked one and a linked one, while hosts that ran an older
brokkr still hold whole checkouts there.

Configured dataset inputs are a second check on every removal the cleaner
makes (`src/clean/inputs.rs`), whatever produced the candidate: each
candidate is compared with each configured input by file identity both
ways (the candidate is the input's object or one of its directories, or
the input is a directory above the candidate) and by lexical path. It
protects data, not spelling: a route through a candidate, by `..` or a
link inside it, may be cut. For a leaf symlink, clean checks the parent
and its ancestors because a directory input includes the link text. A bind mount between candidate and input is
outside this configured-input check. It replaced a lexical
PBF and OSC exclusion on merged-cache names, which an alias or a
case-folding filesystem defeated. Worktree purge, isolated targets,
`cargo clean`, maintenance, lease reclamation and serve reconciliation
carry their own ownership proofs and are not checked against inputs.

Clean takes the configured input paths from the same dataset registry as
bench binding and environment inventory. For retired merge-cache names,
the registry yields the OSC keys from each named snapshot and from the
primary chain. The retired merge operation could use either chain. Clean
uses the keys as written and keeps the registered PBF stem in each cache
name.

Steps are independent. A failed removal, a failed listing in the isolated
target sweep, or a target root Cargo cannot resolve is printed where it
happens and counted, and the clean goes on; the count makes the exit an
error. Only the steps under the target root depend on Cargo's metadata.
An interrupt stops before the next removal or purge victim, and a failed
`--cargo` sweep is returned after the routine clean.

Cleanup inventories read every entry in their designated directories. A
fixed entry or time limit could strand a candidate on every invocation.
Target and library scans retain matching directories, and clean lists one
library scenario's runs at a time. Partial listings record failure counts
and the first path while preserving the candidates already found.

## Counting what went

`src/removal.rs` removes files and trees and counts what each unlink freed. The
invocation's `ConsoleSession` hands every removal path the same `Tally`, and
`cmd_clean` prints it last, whether or not a step failed. The figure is an
estimate of attributable allocation:

- An entry's `st_blocks` are credited after its unlink succeeds, and only
  when the unlink took the inode's last link. A snapshot linked into an ended
  serve generation is thus credited once, to whichever step removes the last
  link, and one a live serve or stack links to is not.
- A partial removal is credited for what went, with no byte count in any
  error.
- Free space read before and after would charge concurrent writers to the
  clean. Measuring trees before removing them would walk each one twice.
- Mutation claims create and drop lease records, so the lease store's own
  files are not counted. Counting them would give a clean that found nothing
  a figure to report.

`remove_tree` is the one recursive remover of the reservation gate, lease
reclamation, the isolated target sweep and serve retirement. Its contract:

- `NotFound` means a missing operand and nothing else. Clean, maintenance and
  serve retirement read it as already gone, and retirement then drops the
  registry entry. An entry that vanishes inside the tree is skipped.
- It crosses no mount at or below the operand (`openat2`). A caller that
  opens the directory itself uses `open_dir`, since a descriptor doesn't show
  whether opening it crossed one.
- Each directory is listed once, before anything in it changes, and each
  subdirectory must still be the one listed when the walk enters it.
- The number of open descriptors doesn't grow with the tree's depth or width.

`git worktree remove` stays Git's, for its lock check. Clean inventories the
checkout by inode before and after, only when the tally will be printed, so
retention eviction pays for no walk. The inventory uses the remover's walk and
is incomplete where that refuses to go. If Git refuses, the inodes that
vanished are credited and the filesystem fallback counts the rest. Two
inventories are compared only when both are complete, because what the second
walk missed would count twice. Once the checkout is certainly gone, an
incomplete first inventory is credited for what it saw. Either way the figure
is marked as partly unmeasured.

Cargo's figure is the sum of the rounded apparent sizes its passes print. It
is reported beside the block count and never added to it. Cargo prints a count
without a size when the size is zero. A pass that failed, or printed no summary
or a size brokkr can't read, marks the figure incomplete.

A build store's units are renamed into its trash under the lock and deleted
after it (`reference/build-store.md`). Clean credits them when they are
renamed, by the sizes the store has recorded.

## Shared build store

Routine clean reserves the main store but leaves its records alone.
Opening it for recovery also collects expired ad hoc builds and missing
configs across checkouts. Only `--all-projects` does that. Even then
clean skips host budget enforcement, which can evict live builds in
unrelated target directories.

For `--cargo`, `Store::for_budget` admits an existing store without
collection. `Store::discard` recovers dead attempts before checking for
live ones. The discard queues trash for disposal and matches a bare
name against the workspace's full package IDs. Cargo's own passes can
still remove artifacts with matching names outside the store.

## Results are not artifacts

A store whose contents cost real time to produce and can't be rebuilt from
the source tree is a result, and a result must not live in a directory
whose purpose is being safe to delete. Placing such a store in a
brokkr-designated directory is how clean spares it, with no special case:

- `brokkr crit` points `CRITERION_HOME` into `.brokkr/bench/` rather than
  criterion's default `target/criterion`, which also puts the baselines out
  of reach of `cargo clean`.

## Disk gate

`src/disk_gate.rs` owns the admission and state-pressure thresholds. The
probe in `src/host/storage.rs` reads one mount table per batch. It gets
the kernel mount ID, available bytes and reported inodes from the same
open path descriptor. The ID groups reports even when source names or path
spellings differ. Separate bind mounts have their own IDs. Storage and
bench host sampling both resolve backing block devices from `st_dev` and
use the parent of a partition.

Cargo build runners probe after `cargo_env` evaluation and caller
removals. The metadata query uses the launch cwd and Cargo config
arguments. For an install from a member in another directory, Cargo
retains its cwd and reloads config from the package path. A metadata
query has one cwd for both. The launch checks an explicit `--target-dir`
or `CARGO_TARGET_DIR` in that case, anchoring it to the launch cwd.
An authoritative check of the rest requires a read-only Cargo query for
the effective install layout. Cargo config inspection is unstable and
does not take an install recipe. Cargo's install dry run can write to
the filesystem during the probe.

Worktree cuts check the slot parent and Git's registration directory.
Slot setup also checks creation of the isolated target directory and
links. Script benches check scratch when they open iteration storage
and check the parent that stages a rustflags build cache. Executable
snapshots, Criterion stages and install copies check the directory that
holds the staging copy. Install checks the registry for copy steps. It
checks Cargo's ledger and bin directory when the install root comes from
the default or the environment. A root chosen by Cargo config gets a
warning pending a query that reports Cargo's effective publication root.

The gate checks planned destinations. A shell command, build script or
Git hook or filter can choose additional paths at runtime. Discovering
those writes would require running the code before admission. Routine
state pressure stays advisory so history and logs can record failures and
cleanup can reclaim space on a pressured state filesystem. The hold
protocol has no storage probe. Missing destination or byte observations
warn. The gate uses a zero available inode count only with a finite,
positive inode total. It
uses current filesystem figures and includes quota effects reported by
`statvfs`. Separate quota queries require filesystem-specific support and
knowledge of who is billed for each write. Estimating bytes and inodes
requires per-writer models even for outputs determined during execution.
Both costs exceed the value for a preflight whose figures can change
during the operation.

## Store maintenance

`src/maintenance.rs` removes the files a SIGKILLed lock holder leaves, the
next time dispatch takes a fresh hold for a command whose spec locks. It
runs only there because only lock holders create those files, so a fresh
hold proves their writers are gone. Snapshot publication and install
preflight require the caller to pass its `LockGuard`. The guard serializes
those operations with other command writers and their recovery passes.

Each writing store owns the enumerator that recognizes its leftovers, such
as the launch store's scan in `src/launch/`. Maintenance supplies the
scanner: it pins each directory it opens, never follows a final symlink,
and looks up every child relative to the pinned parent. A directory it
cannot open and a partial listing are reported. Entries it did read are
still recovered. An explicit clean warns on an incomplete scan and suppresses
its empty summary. Other commands record the scan failure in the run log.
The scanner finishes each listing before recovery changes it and retains
only matching entries and directories it will descend into. Recursive
removal stays under the hold, so no other writer can reuse a name while
it runs.

The foreground `run --with` launcher now lives in the per-user launch
store. The older layout, beside a snapshot in the project's
`.brokkr/artifacts/`, is still checked when that project takes a hold. An
explicit clean also prunes helper digest directories other than the one
the binary embeds. The helper writer also uses the pinned scanner for
interrupted executable copies while holding its own publication lock.

The preview uses the same scan to count maintenance candidates and
obsolete helper digests. The scan alone cannot establish that a matching
entry's writer has stopped. The preview removes nothing and records no
command history. Only `maintenance::run` consumes the fresh hold's phase
and removes entries.

The build ledger has only locked writers. Its scan recognizes interrupted
atomic replacements and the earlier per-PID stages by recipe digest.

Other atomic-replace temporaries (`.NAME.tmp-PID-N`) are outside maintenance on
purpose. A fresh global hold can't establish that every writer is gone.
For example, serve supervisors replace their state under their own
liveness locks.

Serve reconciliation checks ownership and scope before sweeping token
carriers. It retires a released generation only after an empty census or a
confirmed earlier boot. Retirement takes a per-token claim, opens the
derived generation directory without following links below the project root
and removes launch files before unlinking the registry entry. Corrupt
intents keep their records and generation directories. Once the registry
entry is absent, clean can remove the generation directory and its logs.
The same global hold that excludes serve publication also allows cleanup
of unpublished intent stages.

Clean doesn't run after an interrupt either: the interrupted command has
released the lock by then, and another brokkr may already be using the same
paths.

## Preview boundaries

Both modes use the workspace metadata query to resolve the target.
Preview uses the audit environment to disable rustup auto-installation.
It leaves toolchain pins and Cargo config in place. If the query fails,
preview warns and continues with candidates outside the target.
The isolated sweep shares its marker and owner checks with removal. It
skips the reservation, lock and rename steps and uses the removal walk
to count each inode's blocks once per selected leaf.

The reservation gate reclaims free leases even when the caller's mutation
is a no-op. The preview defers that gate, including its backup checks.
It also defers the legacy sidecar FIFO scan, which opens each candidate for
a non-blocking write to detect a reader.

A real clean reports lease reclamation before maintenance checks its own
candidates. Clean's named removals and maintenance's leftovers take a write
claim for each candidate. The isolated target sweep claims the container
through the renames to retired names and deletion. `--cargo` resolves the
target and build directories, and with no package named the workspace
members, with metadata under the prepared environment, then claims both
roots and lends the one claim to every Cargo pass, one per profile and
target, run serially. Cargo chooses the selected packages' individual
artifacts internally, so brokkr claims the whole roots. Brokkr only
nominates profiles, the custom `[profile]` table names of the manifest and
config chain; Cargo merges and validates them, so a nominated profile Cargo
rejects fails its pass rather than being judged by brokkr. Explicit targets
run one per invocation, because Cargo probes every requested target and
opens every layout before removing anything. A preview describes the package
scope without running Cargo clean.

## Worktree purge

`cmd_clean` receives the build root from dispatch and passes it to
`worktree::list_for_clean` and `worktree::purge_all` (`src/worktree.rs`). The
purge uses the same inventory as its count. The build root identifies the
repository and the checkout whose path names the worktree directory. When
the config sits one level up, the project root gives the wrong key. The
purge reports `removed N of M worktrees found for ROOT` when the counts
differ, counting removals as they happen so an error partway keeps the count.

New slots use a 128-bit hash of the canonical build root in their checkout
key. `worktree::list` looks under that key and the earlier 32-bit key for
purge, preview and eviction. Brokkr leaves earlier slots in place because
Git registrations, target links and retention records refer to their paths.

For slots under the earlier key, brokkr checks the Git repository the
checkout's `.git` file identifies. A slot with no `.git` at all stays
eligible for purge by its original key. One whose `.git` exists but doesn't
identify a linked worktree's repository stays in place and counts as a scan
failure. One scan failure doesn't discard the slots already found. If two build roots share that
key and Git gives no distinction, the layout cannot say which root cut it.

Brokkr constructs each isolated target path under Cargo's currently resolved
target root. Reuse requires the slot's target link to match that path and the
directories below the target root to be free of symlinks. That check also
applies before brokkr recreates a missing target directory, and again at
every build in the slot. A build is pinned to the constructed path itself,
never to the link, so repointing the link after the check cannot redirect
it. The link is a derived convenience and records no ownership. During purge,
brokkr removes a link checked and found not to match with the slot and keeps
its destination. This includes links to a former target root after a
configuration change. A link that cannot be checked, because it or Cargo's
target root cannot be read, keeps the whole slot: it is the only route back
to the target.

The purge doesn't spare a worktree with uncommitted work or with a commit no
ref holds, unlike retention eviction: it was asked for by name, and a purge
that quietly kept some would misreport what it reclaimed.

Purge, eviction and stale replacement share one removal (`remove_one`, and
`remove_legacy` for siblings), which takes the hold as a parameter and
returns removed or kept with a reason; only a real error stops a purge.
A corrupt serve intent also keeps the slot because its pins are unknown.
Before deleting anything it keeps a serve-pinned slot, a checkout entry that
is a symlink or not a directory (Git resolves the whole operand and could
remove the worktree it leads to), a checkout whose `.git` names another
repository or identifies none (a standalone repository, a separate Git
directory, a malformed file), and a registration Git has locked. The registration comes from
the origin's `git worktree list --porcelain -z`, so a checkout whose `.git`
file is gone still matches; an unreadable list is an error. Only a matched
registration goes to `git worktree remove`; an unregistered checkout is
removed from the filesystem. When Git refuses, the list is read again and a
lock taken since keeps the checkout; any other refusal falls back to a
directory removal and prune, after which the registration must be gone.

One lock doesn't keep a slot: the one `git worktree add` holds while it runs,
which stays when Git is killed. Three things identify it. The slot's
`.brokkr-cutting` mark doesn't record that the add returned, no index in a
registration naming this checkout shows that it did, and the lock's reason is
Git's `initializing`. Someone could have given that reason by hand to such a
slot, so only the purge acts on it. Git's unlock takes no expected
reason, so brokkr reads the reason again just before it, and an independent Git
client can still replace the lock in between.

A cut (`src/worktree/cut.rs`) runs the steps of `git worktree add` apart: an add
without a checkout, `git reset --hard`, then the origin's post-checkout hook. The
process writing the files is then brokkr's direct child, limited to one
checkout worker and killed with brokkr, and Git holds no lock while it writes.
Filters and anything a hook detaches are outside that bound. The reset
names its registration and checkout explicitly. Like every Git command brokkr
runs for itself, it inherits none of the caller's repository variables, which
would lead it to the live checkout.

The index is the last thing the reset writes. A marked checkout without
one that is provably its own is abandoned. Its files cannot show whether
they were half written or edited, so a later cut never judges, moves or
unlocks it, and takes the next free generation name instead. The choice is
recorded in the mark, so that work staged there later does not make the slot a
candidate again. Two alternatives were rejected. Comparing the files with the
commit takes a truncated or deleted file for a half-written one. Moving the
checkout aside has its own interrupted states, and Git's repair for them
rewrites every worktree of the repository.

Git names a registration after the checkout's directory and hands a free name
out again. A gitfile whose registration is gone would then lead an old checkout
to a new one's index, so each cut first moves such gitfiles out of the marked
slots under every checkout key.

The target dir goes before the checkout because the slot is the only route
back to it: no allocation record exists, so a failure after the target leaves
a slot the next purge finds. An interrupted furnish, between creating the
target and writing the link, is the one gap. The reservation transaction
claims the checkout, slot and target before any deletion. Recursive
removal and Git run while the claim blocks overlapping admissions.
Unrelated admissions can proceed. Git inherits the claim and requires the
registered pathname. brokkr rechecks its identity before invoking Git. That
check can race changes by an independent Git client.
