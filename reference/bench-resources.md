# Script-bench resources

This page covers what one script-bench iteration owns, how its children
borrow it, and what survives a crash. The protocol is
`src/reservations/iteration.rs`, an extension of the launch-lease store
(`src/reservations/`). The handles that carry a script's paths to a child
are `src/bench/resources.rs`. The script-bench runner (`src/bench/runner/`,
`brokkr man bench`) drives the protocol, one owner per iteration. Its tests
run it against real children spawned through the one spawn choke point.

## The owner and its borrows

An iteration holds an **owner lease**: a lease in the per-user store whose
record names every input the run reads (read) and one private **iteration
directory** (write). The directory is `.brokkr-iteration-TOKEN`, `TOKEN`
128 bits, in a location the caller names. It holds `out/`, `scratch/`,
`stdout/`, `stderr/`, `profile/` and `work/`. brokkr alone holds the owner's
descriptor; it's never lent to a child.

Each child launches with a **borrow**: a lease of its own whose record names
its owner and the call's declared resources. A borrow never names a private
resource, since what it uses is the owner's to remove. The child inherits
the borrow's descriptor and nothing else of the store's, as a reserved
child inherits its launch lease. The spawn choke point makes the descriptor
inheritable for that one child, with the parent-death signal and the orphan
token. The spawned child's handle holds the borrow through supervision and
passes it to release after the child is reaped.

A borrow's release gives up brokkr's own copy and tests that no process
holds it any more. That test is the call's completion, the point after
which its outputs and spool can be read as finished. A borrow still held
after the release window is the call's error, and stays a live
reservation.

The owner's release, when the run published or failed, removes the
iteration directory once nothing can use it. A held borrow **pins** its
owner: a scan keeps a free owner while any borrow naming it is held, and an
owner's own release keeps it, as its error, for the same reason. Two crash
cases follow:

- **Crash mid-borrow** (brokkr dies while a child runs): the owner's lock is
  free and the child's borrow is held. Every scan keeps the iteration until
  the child and everything that inherited its descriptor are gone; the scan
  after that reclaims both.
- **Crash after a child's exit**: neither lease is held, and the next scan
  reclaims both: the borrow's record and lock, and the owner's directory.

The store transaction classifies leases before it claims free owners.
It drops free locks during inventory, then takes a bounded batch under
the serial flock and checks each record again before reclamation.
A claim holds the free lease's exclusive flock and leaves its record
visible while removing private resources outside the transaction. Before
admission, brokkr takes the serial flock again and refreshes the inventory.
A free borrow-named lease owns and pins nothing, so the scan can retire
its files as it classifies them.

A possibly held lease with an unreadable record may be a borrow of any
owner. The scan keeps free owners while such a lease exists. If the scan
can take an ordinary lease's lock but cannot read its record, it keeps the
lease files for inspection and reclaims no paths from them. The free lease
does not block admission on its own. A held borrow whose owner record
cannot be established still blocks admission.

brokkr reads `HOME` once for the reservation realm and pins the store
directory on its first successful open. The serial flock, lease
publication, scans, and release use that directory. If the advertised name
stops reaching it, the reservation operation fails. With no home, brokkr
cannot create leases, and gated mutations use a local mutex.

Inventory, conflict checks and publication share the serial flock. The
transaction also orders syncs for ordinary records and lock-file retirement
so a crash leaves enough state to recover their private resources. Moving
those syncs outside the transaction would require a recoverable intermediate
state that every scanner understands. Recursive removals, backup searches,
Git, and release polling and observers run while individual claims are held.

The scan accepts regular records up to 64 MiB and requires absolute
resource paths. A record holds a UTF-8 path as a JSON string and any other
path as its native bytes, so a lease can name every path Linux allows.
Version 1 reads as untied. Version 2 records the owner and borrow ties, and
version 3 records private directory allocation. A held borrow must name an
owner in the scan and may reserve paths without owning them.

Borrows and short-lived mutation claims own no private resources. Power
loss releases every hold. brokkr publishes and retires these leases without
syncing. For leases that own private resources, brokkr syncs the store
directory chain and its record before creating their resources.

Both transient lease types use `ID.borrow.lock` and `ID.borrow.record`.
The record distinguishes a borrow of an iteration from a standalone
write claim. As with any lease,
brokkr takes the flock on `ID.pending` before renaming it to the lock name.
The lease and orphan stores share lock publication and cleanup
(`src/pending_lock.rs`). Publication preserves an existing lock at the
final name. A scan can remove a pending file when its
modification time is at least 60s from the current clock in either direction
and the scan can take its flock.
Explicit reclamation reports pending locks and temporary records it could
inspect but could not remove. This free residue does not block admission.

The borrow names let a scan clear what a power loss can leave:

- A free borrow-named lease is removed without its record being read:
  temporary, record, then the lock. A removal that fails leaves the lock
  for the next scan, with a warning, and blocks nothing.
- A borrow whose record couldn't be published is removed the same way.
- A borrow-named record or temporary is removed once its lock and pending
  name are certainly absent.
- A held borrow-named lease requires a valid borrow or write claim record.
  Otherwise its resources are unknown.

A borrow under the ordinary names, as older brokkr wrote them, is read,
pins its owner and is reclaimed as an ordinary lease is.

## Admitting a call

A call declares resources: absolute paths, each with the access the call
needs. It also declares, implicitly, its own stdout and stderr spools for
writing, its working directory under `work/` and, for a call marked
`hotpath`, its report (Hotpath reports, below). Bound inputs use their run
pins. Other paths resolve at the call.
The store transaction applies three checks before publishing the borrow:

1. **Read-only veto.** A declared write overlapping an input (as recorded,
   and as it resolves now) or an earlier call's spool is refused. The veto
   covers both the current spool name and writes through any name for the
   pinned inode. Replacing a separate hard link atomically is allowed. This is
   "inputs are read-only for the run": an input's preflight digest stays
   current.
2. **Authority.** Every declared path, as it resolves now, must lie within
   an owner resource, and a write only within one the owner writes.
   Lexical containment alone authorizes nothing, so a path a child turned
   into a link out of the iteration is refused.
3. **Conflicts.** The ordinary rule (overlap where either side writes)
   applies against every reservation except the authorizing owner, sibling
   borrows included. A borrow a surviving helper of an earlier call still
   holds refuses a later call that writes what it uses. An unknown lease
   refuses every call, as it refuses every launch.

The owner lease itself is admitted like a launch: refused when its inputs or
its directory conflict with any reservation.

During overlap checks, the input read hold and mutation gate resolve relative
operands against brokkr's current directory. If brokkr cannot read that
directory, they refuse the relative operand. Absolute operands can still be
resolved.

## brokkr's own creations

brokkr makes the iteration's areas, scratch directories, spools and reports
through directory descriptors it opened when it laid the iteration out,
never following a link. Before each creation it checks that the iteration
directory and the area still name the directories it made, by identity and
without following a link. After it, brokkr checks that the advertised path
names what it made. A child that displaced `stdout/`, `stderr/` or
`scratch/`, by a link or by a plain directory, makes the next creation
there fail, rather than write somewhere the reservations don't name.

A spool, and a scratch directory, is admitted as a write through the same
three steps before brokkr creates it, so a sibling borrow still reserving
the area refuses it. brokkr records the scratch name only after publishing
and checking the directory. It records the call index and pins the spools
only once both spools, any report, and the borrow are ready. On failure
brokkr tries to remove the entries it can still identify as its own.

The call creates its working directory under the admitted borrow. The
runner creates its marker FIFO through the held directory descriptor and
checks the advertised name. The child changes into the pinned directory
before exec, so ordinary relative writes stay in its own working directory.
External executable lookup still resolves relative names and PATH entries
from the project root. The iteration lease reclaims the working directory,
its FIFO and any files the child leaves there.

The read-only veto checks both the recorded input and the caller's current
spelling. An unresolvable input name refuses admission.

## brokkr's own file access

The script's file builtins and a call's stdin are brokkr reading and
writing through a handle (`docs/commands/bench.md`, Files). Each is
admitted as a call declaring that one path would be. Writes take a borrow
while staging and publishing the new file. A read takes its descriptor
under the transaction or under the covering borrow.

- **Opening for reading**: `read()`, `filesize()`, and a call's `stdin`.
  The call opens stdin under its borrow and hands the child a fresh
  descriptor at offset zero. brokkr opens an iteration entry through
  its area's held descriptor with `O_NOFOLLOW`, after checking the
  advertised directory. It reopens a bound input through the run's
  descriptor. Both opens require a regular file.
- **Opening a spool**: a spool opens only as the inode its call wrote. The
  iteration keeps a descriptor on every spool until it ends, so a file a
  child put in its place can't reuse the identity it checks.
- **Preparing the page cache**: a call's `cold` and `warm`, inputs only.
  After the call is admitted, brokkr opens each input as `read()` opens it,
  and does every write-back, advice, read and residency scan through that
  one descriptor. A prepared input that is also the call's stdin must be
  the same inode as the descriptor admission opened for it.
- **Prepared inodes and writes**: brokkr looks at each existing file the
  call declares written by its own path, and refuses it when it's a
  prepared inode. A declared directory isn't searched. A link a child makes
  afterwards is outside the guarantee, as any child's namespace work is.
- **A preflight's `page_cache()`** reopens the input through the run's read
  hold.
- **Writing**: `write()`, an output only. It's admitted as a write, so the
  read-only veto refuses symlinks to a reserved input. brokkr fills a
  fresh sibling through `out/`'s held descriptor, then atomically renames
  it over the output. Replacing a hard link removes that name and
  preserves the input inode and its contents. A directory is refused.
  brokkr verifies the advertised path after publication.

The boundary is the namespace's, as for creations. A child moving a held
directory or replacing a name while brokkr works is detected afterwards,
where a check can see it, and makes the operation fail. It isn't prevented,
and a check after the fact undoes no I/O. A spool's inode check proves the
file is the one its call wrote, not that nothing wrote it since; only
declared writes are refused.

## What a child does with a path

What a child does with a path after its admission is outside the guarantee.
Handles reserve what they name; they don't confine a child, and a literal
string a child treats as a path is undeclared. The guarantee rests on a
child, and every process it starts, keeping the borrow descriptor it
inherited while it can still use the iteration. A child that closes it can
make its call look complete and, with brokkr gone, its iteration
reclaimable.

## Handles

A handle is a path with an origin, and the origin gives its default access
in a call that passes it:

| origin | made by | default access | writable |
|---|---|---|---|
| input | a bound file-valued param | read | no |
| output | the iteration, a path under `out/`, not created | write | yes |
| scratch | the iteration, an empty directory under `scratch/` | write | yes |
| spool | a finished call's stdout or stderr | read | no |

Inputs are the first handles an iteration holds. A spool lives under
`stdout/` or `stderr/`, and a result exposes it as `stdout_file` or
`stderr_file`.

A call's `reads` and `writes` lists override the default. They also declare
handles the argv doesn't show: a path inside a file the script wrote, or a
`--output=PATH` spelling. A call's `stdin` is read, over its argv default.
brokkr refuses:

- a handle in both lists
- an input or a spool in `writes`
- the stdin handle in `writes`

Every refusal is judged on the lists as given, before they fold into one
access per path. Output and scratch names are one path component, each
given once per iteration.

The file builtins take a file's handle: `read()`, `filesize()` and `stdin`
take an input, an output or a spool, and `write()` takes an output. A
scratch handle names a directory, and none of them takes it. brokkr
recognises a handle by a protected metatable it made, never by a key, so no
data can pass for one.

Only a bound param makes a file an input. The resolved config `config()`
returns holds every other file entry as its path string. A file a script
picks from it is undeclared, like any literal, and is neither reserved,
digested nor paired; a script that needs one reserved binds it with a
param. So the file builtins that take handles (`read`, `write`, `filesize`)
reach a config file only through a bound param.

## The run's inputs

An iteration's owner lease reserves the inputs only while the iteration
lives, and their digests are taken before the build, so the invocation
itself holds them too. Once its params are bound, before hashing, the runner
takes a **read hold**: an untied lease reserving for reading every bound
input of every arm (`docs/brokkr.toml.bench.md`, Binding params), each path
once.
The read hold is refused:

- like a launch, when any reservation writes an overlapping path
- when any lease can't be established
- outright without a lease store; it never degrades to an unreserved run

It's held until the last arm ends, its publication included, and lent to
no child. Each arm's iterations still list that arm's own inputs, in its
handles' order, a file two of its values share listed for each.

The arms and rounds runners prepare the same invocation state. They open
the destination and hold the union of bound inputs before preflight. The
contract driver runs the same hook calls and binding checks with fixtures
for child, file and revision observations. It has no publication, input
reservation or filesystem digest to perform.

The read hold pins each input with a descriptor before preflight. The
digest, preflight page-cache checks, and iteration reads by brokkr use
that object. Iteration admission and declared calls refuse an input
name that now resolves to a different object. A child that receives an
input in argv still opens the pathname itself. A file replacement by an
independent writer can race that open, and an in-place write can change
the bytes of a pinned inode.

A crash frees the read hold for reclamation. A surviving child keeps the
iteration owner and its input reservations alive through its borrow.

A plain dataset can select its tree codec with `tree_digest`. The default
legacy fold preserves existing pins. It sorts pairs of lossy relative
path text and XXH128 values, then hashes each path, NUL, lowercase hex
digest, and newline. It hashes links as XXH128 of `symlink\0` followed by
their native target text. A file reached through a link out of the tree
is outside both the tree digest and its read hold.

The v1 fold starts with the bytes `brokkr-tree-v1\0`, then appends records
sorted by their native relative path bytes. Each record starts with an
ASCII `d` for a directory or `f` for a file, then the path length as an
unsigned 64-bit little-endian integer, then the path bytes. A file record
ends with the 16 big-endian bytes of its XXH128 content digest. The root
has no record. The XXH128 of the complete stream is the tree digest.

For v1, the kernel resolves every entry below the pinned root with
`openat2` and the no-mount-crossing and no-symlink flags. The walk checks
each directory's stamp around its listing and refuses unsupported entry
types. The walk observes entries across time, so an independent writer
can still change an entry after its check. The lease coordinates brokkr
writers during a run, and neither codec takes a filesystem snapshot.

A dry run uses any current hash cache entries and keeps cache misses in
memory. It skips the read hold so it checks the invocation without writing
a lease. A real run takes the hold and checks the inputs again.

The file digest cache in `src/preflight/digest/cache.rs` accepts ext-family,
XFS and Btrfs files when Linux reports a unique mount ID. brokkr reads the
mount ID and file stamp from the same descriptor it would hash. A cache hit
requires the same boot, mount, device, inode, size, mtime and ctime. Both
timestamps must be over two seconds old before a lookup or a cacheable read.

The versioned cache stores inode keys without paths. A save takes a
nonblocking exclusive lock, merges the bounded on-disk records with this
request's records, and publishes by atomic replacement. Readers can use
either complete version during a save. See "Unswept state" in
`docs/commands/clean.md` for the size and entry limits.

A preflight child can write an input because preflight accepts paths as
strings and the child opens them directly. An iteration child can also
access files through strings outside its declared resources.

A preflight's children run before the digest, so what they wrote is what
gets recorded. `validate_built()`'s run after it, and take the same path
strings. Once any of them has run, the runner digests every arm's inputs
again through the read hold and refuses the invocation if a digest moved,
pinned or not. The first digests stay the recorded ones. The second check
compares two observations: it doesn't see a change made and undone, and it
isn't repeated for what a build script or an independent writer does later.

## Preflight children

A preflight runs before any build and outside any iteration. Each child
gets its own lease, with an empty resource list: preflight passes that
lease to the spawn choke point, which lends its descriptor to that one
child. Admission scans the store to reclaim free leases and refuses if the
scan cannot account for a lease. The child dies with brokkr and has the
orphan token, as any reserved launch does. Preflight runs from the live
project root so probes can inspect project-relative files before the
benchmark starts.

The lease's release after the child is reaped is the call's completion, as
a borrow's is: a descendant still holding the lease past the release window
fails the call. That's cooperative, as a borrow is: a child that closes the
descriptor escapes it. brokkr captures a preflight child's output through
pipes, bounded as a result's preview is, and stores none of it.

A `validate_built()` child is reserved, supervised and captured the same way
(`src/bench/runner/probe.rs`). It differs in what it runs: the snapshot and
recorded environment of the build its arm measures, as an iteration's call
runs them, with no marker FIFO. The snapshot is a path, and its runtime
libraries stay in Cargo's output directories, so the guarantee is that the
hook and the iterations run the same selected file and environment, not that
nothing changed them between.

## Builds and validation

Both runners make every distinct build before measuring anything
(`src/bench/runner/builds.rs`), in this order:

1. Build each distinct cargo request once.
2. Run `validate_built()` for every planned bench, commit and arm whose
   build was made.
3. Digest the inputs again, if step 2 ran a child.
4. Publish the failed builds.
5. Measure.

Nothing reaches the store or the outbox before step 4, so a refusal leaves
no trace of an invocation whose params were wrong. A stop is checked after
step 3 as well as inside it, and wins over any refusal. When the build phase
itself ends early, by a stop or by HEAD being off the commit when a live
build is due, steps 2, 3 and 5 are skipped and step 4 still runs. An
interrupted build is published for the first arm it serves only.

A single lifecycle serves scripts with and without the hook, so declaring
one adds a stage and changes neither what is built nor when.

## Spools

Each call's stdout and stderr go to its two spools. brokkr creates them
under `stdout/` and `stderr/`, both named by the call's index in the
iteration, and hands them to the child as those descriptors. There's no
pipe and no drain thread, so nothing about either is bounded, and the
scratch drive holds both whole until the iteration ends. Both are pinned
and read-only from their making, as every spool is.

The call returns the stdout spool only when its borrow's release succeeded.
The runner keeps the stderr spool apart from the call, so it snapshots its
end even when the release failed. The stored capture then says the call
was still held, so what it holds is what was there, not the final
contents.

A preview reads a spool's first bytes, and a tail its last. Both read an
exact range based on an observed size through the spool's descriptor. If a
shrink leaves that range unreadable, the read fails. A failed tail read
records the tail as unreadable. A preview shorter than the spool by design
remains valid. Feeding a result onward passes a spool, a read-only handle,
as an argument or as the next call's stdin.

The runner previews the first MiB of each spool and, of stderr, the last
MiB as well; the script sees those and both spools' handles. The store
keeps of each child's stderr its observed size and its last 64 KiB as text,
within a run budget of 16 MiB of raw tail bytes (`reference/bench-store.md`,
The run document). A child's whole stderr is never stored: the spool is
removed with its iteration.

## Hotpath reports

A call marked `hotpath` (`docs/commands/bench.md`, Hotpath capture) gets a
report file under `profile/`, named as its spools are. Its borrow declares
the report written, beside the spools, inside the same admission. Once the
call is admitted, brokkr creates it empty with
`O_CREAT | O_EXCL | O_NOFOLLOW` through the area's held descriptor. The
child is told its path in `HOTPATH_OUTPUT_PATH` and writes it by that path.

No handle ever names the report, so no script output or call can claim it,
and while the call's borrow is held any other call declaring it conflicts.
brokkr reads it once the borrow's release proved no holder is left,
admitted and opened as `read()` opens a file. A report read while something
the child started still holds the call isn't read at all. Unlike a spool,
its inode isn't pinned: what a child wrote there is evidence it supplied,
and a report a child replaced is read as what it is.

While a call's borrow release waits for its last holder, the caller may run
an observer between the window's polls. The runner drains the child's
marker FIFO there. A successful release gets a bounded final drain before
the runner closes the FIFO. A failed release closes the FIFO and marks
possible unread records. Each FIFO belongs to one child's evidence.

## Placement and cleanup

The runner places every iteration directory in `SCRATCH/bench-iterations/`,
`SCRATCH` the host's resolved scratch directory
(`layout::bench_iterations_container`), so a script bench writes to the
configured scratch drive. Only its lease removes the iteration directory,
at the owner's release or in a later scan. `brokkr clean` has no name for
it, and reclaims free leases in every project by the path each lease
recorded.

brokkr records the proposed directory path before creating an empty sibling
`.brokkr-private-ID`, where `ID` is the lease token. It pins the parent
and records the device and inode of both directories before moving the
empty directory to the proposed path with a no-clobber rename. It syncs
the parent and records the directory as reclaimable before laying it out.
A crash before the identity is durable can leave an empty staging
directory. A proposal alone gives brokkr no authority to remove either name.
The advertised parent must resolve to the pinned parent. A failed
inspection reports the filesystem error.

To reclaim a recorded directory, brokkr checks the parent identity and
moves the directory back to the staging name. It checks the identity of
what moved before removing the tree. Retries can resume at either name.
If another process replaces the public name during the move, brokkr tries
to restore the replacement and keeps it for inspection if restoration
fails. For every private directory, including legacy records, the removal
opens entries relative to held directories with Linux `openat2`. It unlinks
symlinks and refuses to cross mounts, including bind mounts. It keeps a
stack of names and identities, reopening each parent through `..` and
checking parent and child identities on ascent. If it reaches
a mount, it retains the lease and can retry after the mount is removed.
Private paths in version 1 and version 2 records can still be reclaimed by
path when the record has no inode identity.

Before trimming, brokkr checks the container for other iteration names,
then for populated staging directories. A cleanup that moves a tree
between checks leaves it visible under the staging name. Empty stages left
by interrupted allocation allow trimming.

Under the serial flock, iteration admission checks each missing container
component as a write against the reservation inventory before creating any
directories. An existing shared container needs no write claim of its own.

Before a run and again when opening each iteration, the runner checks the
resolved container against the project's state root (`.brokkr/`). It follows
existing symlinks before later `..` components and treats absent names as
directories that can be created.

The state root's own `bench-iterations` is allowed, including when
`scratch = ".brokkr"`, as long as every directory on its folded spelling,
from `.brokkr` down, is a real directory: a symlink there refuses the run, as
it does for every brokkr store under the state root. Other commands prune
their own state stores as part of publication. Filesystem probes and
iteration placement use the configured scratch path.

Clean checks fixed-name and configured removal candidates against the lease
store, as it does worktree removals. Cargo resolves the target and build
directory for `clean --cargo`. Brokkr holds a write claim over both while
Cargo removes package artifacts. The isolated-target sweep claims its
container, which covers the names it uses to retire and delete caches.

The gate protects traversed symlinks and existing directories exited by
`..` against removal without granting authority over their contents.
It compares lexical paths, resolved paths, traversal dependencies and
recorded device and inode identities. Identity matches existing operands
reached through hard links, bind mounts and case folding. Missing entries
use prospective suffixes under their nearest existing directory. Records
without identities use spellings. The gate is per user and applies across
projects. Independently managed output trees, including another program's
cleanup, are outside its scope.

Pbfhogg's recovery copies can sit beside an output or in its staging tree.
The guarded legacy scratch and verify removals search for those copies
while holding a write claim. Moving the copies to a separate store requires
a pbfhogg publication change and a migration for existing output layouts.

Filesystem removals act through a pinned parent and recheck the final
entry. Linux unlink and rename still take entries by name. The recheck
cannot fence an independent writer between the check and the syscall.
The reservation gate coordinates cooperating brokkr mutations. Fixed
service and diagnostic files use their own stores' publication authority.
