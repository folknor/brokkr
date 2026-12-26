# Atomic file replacement

This page defines how brokkr chooses a destination, stages bytes and
confirms publication in `src/atomic_write.rs`.

## Destination and staging

Brokkr selects the final entry before staging. Ordinary replacement
resolves an existing target, including a symlink to an existing file.
A dangling final symlink is replaced at its own entry. Entry replacement
uses the supplied final name. The durable writer refuses a final symlink
when it opens the destination. Its caller vouches for the durable
reachability of the parent, including any intermediate symlinks. The
directory sync confirms publication in the opened parent. The caller
knows the path to that parent and supplies its durability guarantees.

Brokkr keeps the selected parent directory open through creation, rename,
directory sync and cleanup. Buffered and streamed writers fill the
descriptor of an exclusively created sibling file. Brokkr checks the device
and inode before removing an abandoned stage. For a per-process symlink
that brokkr cannot open, it checks the entry directly in the opened directory.
If metadata lookup fails on an open probe or symlink, brokkr retries on
the descriptor. If both lookups fail, brokkr leaves the entry in place.

A stable stage uses `.<name>.partial` so a retry can reclaim an interrupted
write. Brokkr claims the inode before removing any previous stage and claims
the new inode before writing to it. A competing stable writer gets
`WouldBlock` while the current writer fills, publishes or cleans up its file.

Brokkr reserves the socket descriptor before creating a stable stage.
If brokkr cannot identify or claim the new inode, it leaves the name for
a retry because another writer can already own it. After a successful
claim, brokkr checks ownership on cleanup while the claim remains live.

The claim binds a Linux abstract Unix socket keyed by device and inode.
It covers writers that share a network namespace and observe the same inode
identity, including writers that use different paths to the same entry.
Closing the socket releases the claim, including when the process exits.
The command hold still covers transactions that publish multiple entries or
coordinate with other operations.

## Permissions and publication

Brokkr requests `0o600` for the stage and checks that group and other
permission bits are clear before filling it. It sets the publication
permissions after writing. A caller can select exact bits or inherit the
destination's bits as observed before writing. Inheritance for
checkout-owned state applies to regular files. For ordinary creation
permissions an empty sibling probe observes the umask and the directory's
default access control list. Brokkr sets and verifies `0o600` before
publishing seed journals and bench outbox entries so the owner can reopen
them for recovery. The destination gets the new inode's ownership,
access control list and extended attributes from the filesystem at
creation and from the permission change at publication.

Brokkr checks the staging entry's identity and link count before changing
permissions and again after syncing the file. The caller must exclude other
mutators of the staging and destination entries. This includes tools that
modify the directory directly and writers outside the claim's namespace.
Linux rename and unlink take names, so the caller's exclusion must last
from the identity check through the operation. The caller knows which
other writers can reach the directory and can coordinate with them.

The atomic tier attempts to sync the directory after the rename. A sync
error leaves the published file in place and is reported through the
caller's diagnostic channel. Filesystems that refuse directory sync
outright get a run-log detail. The durable tier requires successful
directory sync and reports a separate error when the rename succeeded
and the sync failed.
