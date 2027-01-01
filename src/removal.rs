//! Removing files and trees, and the tally of what that freed.
//!
//! A removal is counted as it happens. Each entry is inspected immediately
//! before its unlink, and its allocated blocks are credited when the unlink
//! succeeds and the entry was the inode's last link. A file with several
//! links among the removed trees is therefore credited once, at its last
//! link, whichever step removes it. One that a link elsewhere keeps is not
//! credited, and a tree removed halfway is credited for what went.
//!
//! The figure is an estimate of attributable allocation, not a free-space
//! delta: an open descriptor, a running image or a shared extent can keep
//! blocks, and two processes unlinking the last two links at once can both
//! miss them. Free space read before and after would charge every other
//! writer on the filesystem to the clean, and measuring trees first would
//! walk each one twice.
//!
//! [`remove_tree`] is the one recursive remover of the reservation gate,
//! lease reclamation, the isolated target sweep and serve retirement. It
//! crosses no mount at or below its operand, and reports `NotFound` only for
//! a missing operand: callers read that as "already gone", which must never
//! describe a tree left half removed.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Device and inode.
type Identity = (u64, u64);

/// What one invocation's removals freed. `ConsoleSession` hands the one tally
/// to every removal path; `brokkr clean` prints it.
#[derive(Default)]
pub(crate) struct Tally(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    bytes: u64,
    /// An entry went, whatever it was credited.
    removed: bool,
    /// Trees a child process removes are inventoried around it.
    inventories: bool,
    /// A child's removal could not be measured in full.
    unmeasured: bool,
    cargo: Option<CargoCount>,
}

#[derive(Default)]
struct CargoCount {
    /// `None` until a pass reported a size.
    bytes: Option<u64>,
    incomplete: bool,
}

impl Tally {
    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Credit an entry that went, or was moved aside to go once the lock is
    /// free.
    pub(crate) fn removed(&self, bytes: u64) {
        let mut counts = self.counts();
        counts.bytes = counts.bytes.saturating_add(bytes);
        counts.removed = true;
    }

    /// Whether any entry was removed, credited or not.
    pub(crate) fn removed_anything(&self) -> bool {
        self.counts().removed
    }

    /// Have [`inventory`](Self::inventory) walk from here on. Only a command
    /// that prints the tally asks, so others do not pay for the walk.
    pub(crate) fn measure_children(&self) {
        self.counts().inventories = true;
    }

    /// The tree at `path` before a child process removes it, when asked for.
    pub(crate) fn inventory(&self, path: &Path) -> Option<Inventory> {
        let wanted = self.counts().inventories;
        wanted.then(|| Inventory::of(path))
    }

    /// Credit what the child removed of `before`, by what is left at `path`.
    /// A comparison with an incomplete side is not made: entries the second
    /// walk missed would be credited here and again when they are removed.
    /// With the tree certainly gone nothing is left to count twice, so even
    /// an incomplete `before` is credited for what it saw.
    pub(crate) fn settle(&self, before: Option<Inventory>, path: &Path) {
        let Some(before) = before else { return };
        let after = Inventory::of(path);
        let gone = after.complete && after.inodes.is_empty();
        if gone || (before.complete && after.complete) {
            let mut vanished = before
                .inodes
                .iter()
                .filter(|(id, _)| !after.inodes.contains_key(*id))
                .peekable();
            if vanished.peek().is_some() {
                self.removed(vanished.fold(0, |sum: u64, (_, seen)| {
                    sum.saturating_add(seen.releasable())
                }));
            }
        }
        if !before.complete || !after.complete {
            self.counts().unmeasured = true;
        }
    }

    /// One `cargo clean` pass: the size it reported, or `None` when it failed
    /// or reported none that could be read. Cargo counts apparent lengths, so
    /// the sum is kept apart from the allocated bytes.
    pub(crate) fn cargo_pass(&self, reported: Option<u64>) {
        let mut counts = self.counts();
        let cargo = counts.cargo.get_or_insert_default();
        match reported {
            Some(bytes) => {
                cargo.bytes = Some(cargo.bytes.unwrap_or(0).saturating_add(bytes));
            }
            None => cargo.incomplete = true,
        }
    }

    /// The line a finished clean prints; `None` when nothing was removed, no
    /// child's removal went unmeasured and no Cargo pass ran.
    pub(crate) fn summary(&self) -> Option<String> {
        let counts = self.counts();
        if !counts.removed && !counts.unmeasured && counts.cargo.is_none() {
            return None;
        }
        let mut line = format!("freed about {}", crate::output::format_bytes(counts.bytes));
        if counts.unmeasured {
            line.push_str(" (some worktree removals could not be measured)");
        }
        match &counts.cargo {
            None => {}
            Some(CargoCount { bytes: None, .. }) => {
                line.push_str(", Cargo removal size unknown");
            }
            Some(CargoCount {
                bytes: Some(bytes),
                incomplete,
            }) => {
                line.push_str(&format!(
                    ", plus {} by Cargo's count",
                    crate::output::format_bytes(*bytes)
                ));
                if *incomplete {
                    line.push_str(" (incomplete)");
                }
            }
        }
        Some(line)
    }
}

/// The inodes of a tree a child process is about to remove. Links are
/// counted within the tree, since none is removed between the observations.
pub(crate) struct Inventory {
    inodes: HashMap<Identity, Seen>,
    complete: bool,
}

struct Seen {
    bytes: u64,
    links: u64,
    names: u64,
    directory: bool,
}

impl Seen {
    fn releasable(&self) -> u64 {
        if self.directory || self.names == self.links {
            self.bytes
        } else {
            0
        }
    }
}

impl Inventory {
    /// Allocated bytes, counting hard links once within this tree.
    pub(crate) fn size(root: &Path) -> Option<u64> {
        let inventory = Self::of(root);
        inventory.complete.then(|| {
            inventory
                .inodes
                .values()
                .fold(0u64, |sum, seen| sum.saturating_add(seen.bytes))
        })
    }

    fn of(root: &Path) -> Self {
        let mut out = Self {
            inodes: HashMap::new(),
            complete: true,
        };
        if let Err(e) = out.walk(root)
            && e.kind() != io::ErrorKind::NotFound
        {
            out.complete = false;
        }
        out
    }

    /// The remover's own walk, so a mount or a replaced directory is not
    /// entered here either; it leaves the inventory incomplete.
    fn walk(&mut self, root: &Path) -> io::Result<()> {
        let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        };
        let parent = File::open(parent)?;
        let name = CString::new(name.as_bytes())?;
        let entry = stat_at(&parent, &name)?;
        self.see(&entry);
        if !entry.directory {
            return Ok(());
        }
        let opened = open_same(&parent, &name, entry.identity)
            .map_err(|e| below("cannot open", root, &e))?;
        let mut walk = Walk::new(Act::Observe(self), root);
        walk.enter(name, &entry, opened, None)?;
        walk.run(Some(&parent))
    }

    fn see(&mut self, entry: &Entry) {
        self.inodes
            .entry(entry.identity)
            .or_insert_with(|| Seen {
                bytes: entry.bytes,
                links: entry.links,
                names: 0,
                directory: entry.directory,
            })
            .names += 1;
    }
}

fn allocated(blocks: u64) -> u64 {
    blocks.saturating_mul(512)
}

/// Unlink one non-directory.
pub(crate) fn unlink(tally: &Tally, path: &Path) -> io::Result<()> {
    // The size is for the tally alone, so failing to read it stops nothing.
    let meta = std::fs::symlink_metadata(path).ok();
    std::fs::remove_file(path)?;
    tally.removed(meta.map_or(0, |meta| {
        if meta.nlink() > 1 {
            0
        } else {
            allocated(meta.blocks())
        }
    }));
    Ok(())
}

/// Remove one empty directory.
pub(crate) fn remove_dir(tally: &Tally, path: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(path).ok();
    std::fs::remove_dir(path)?;
    tally.removed(meta.map_or(0, |meta| allocated(meta.blocks())));
    Ok(())
}

/// `unlinkat` of one entry of a pinned directory.
pub(crate) fn remove_at(
    tally: &Tally,
    parent: &File,
    name: &OsStr,
    flags: libc::c_int,
) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    let entry = stat_at(parent, &name).ok();
    unlink_at(parent, &name, flags)?;
    tally.removed(entry.map_or(0, |entry| entry.releasable()));
    Ok(())
}

/// What [`remove_tree`] may take as its operand.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Accept {
    /// A real directory only.
    Directory,
    /// A real directory, or a symlink, which goes as the link.
    DirectoryOrLink,
}

/// Remove the tree `name` in `parent`, following no link and crossing no
/// mount. `expected` is the identity the caller already established.
pub(crate) fn remove_tree(
    tally: &Tally,
    parent: &File,
    name: &OsStr,
    accept: Accept,
    expected: Option<Identity>,
    shown: &Path,
) -> io::Result<()> {
    let name = CString::new(name.as_bytes())?;
    let entry = stat_at(parent, &name)?;
    if expected.is_some_and(|expected| expected != entry.identity) {
        return Err(changed());
    }
    if !entry.directory {
        if entry.link && accept == Accept::DirectoryOrLink {
            unlink_at(parent, &name, 0)?;
            tally.removed(entry.releasable());
            return Ok(());
        }
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let root = open_same(parent, &name, entry.identity)?;
    let mut walk = Walk::new(Act::Remove(tally), shown);
    walk.enter(name, &entry, root, None)?;
    walk.run(Some(parent))
}

/// Remove everything in the pinned `dir` except the entry `keep`. The caller
/// opened `dir` through [`open_dir`], so it is no mount itself.
pub(crate) fn clear_dir(tally: &Tally, dir: &File, keep: &OsStr, shown: &Path) -> io::Result<()> {
    let mut walk = Walk::new(Act::Remove(tally), shown);
    let entry = Entry::of(&dir.metadata()?);
    walk.enter(CString::default(), &entry, dir.try_clone()?, Some(keep))?;
    walk.run(None)
}

/// Open the directory `name` in `parent`, refusing a link and a mount.
pub(crate) fn open_dir(parent: &File, name: &OsStr) -> io::Result<File> {
    open_at(parent, &CString::new(name.as_bytes())?)
}

/// One directory being emptied.
struct Frame {
    name: CString,
    identity: Identity,
    /// Sampled on entry: emptying a directory can shrink it.
    bytes: u64,
    dir: Option<File>,
    /// Subdirectories still to enter, as they were when listed.
    pending: Vec<(CString, Identity)>,
}

/// What a walk does with what it finds.
enum Act<'a> {
    Remove(&'a Tally),
    /// Record every entry. One that cannot be read leaves the inventory
    /// incomplete and the walk goes on.
    Observe(&'a mut Inventory),
}

struct Walk<'a> {
    act: Act<'a>,
    shown: &'a Path,
    stack: Vec<Frame>,
}

/// Frames that keep their descriptor. A directory is removed through its
/// retained parent, so an empty one needs no search permission. One that was
/// descended through was searchable, so `..` reaches anything older, and
/// neither depth nor width runs the process out of descriptors.
const OPEN_FRAMES: usize = 2;

impl<'a> Walk<'a> {
    fn new(act: Act<'a>, shown: &'a Path) -> Self {
        Self {
            act,
            shown,
            stack: Vec::new(),
        }
    }

    /// An entry that failed: the end of a removal, a gap in an inventory.
    fn failed(&mut self, error: io::Error) -> io::Result<()> {
        match &mut self.act {
            Act::Remove(_) => Err(error),
            Act::Observe(inventory) => {
                inventory.complete = false;
                Ok(())
            }
        }
    }

    /// Where the walk stands. Built for messages only: a path per directory
    /// would cost a deep tree its depth squared.
    fn at(&self, name: &CStr) -> PathBuf {
        let mut path = self.shown.to_path_buf();
        for frame in self.stack.iter().skip(1) {
            path.push(OsStr::from_bytes(frame.name.to_bytes()));
        }
        if !self.stack.is_empty() {
            path.push(OsStr::from_bytes(name.to_bytes()));
        }
        path
    }

    /// Unlink `dir`'s entries other than directories, which are queued with
    /// the identity they were listed with. The listing is finished first: it
    /// is read once however many subdirectories follow, and never while the
    /// directory changes under it.
    fn enter(
        &mut self,
        name: CString,
        entry: &Entry,
        dir: File,
        keep: Option<&OsStr>,
    ) -> io::Result<()> {
        let names = match list(&dir) {
            Ok(names) => names,
            Err(e) => {
                let error = below("cannot list", &self.at(&name), &e);
                return self.failed(error);
            }
        };
        let mut pending = Vec::new();
        for child in names {
            if keep == Some(child.as_os_str()) {
                continue;
            }
            let child_name = CString::new(child.as_bytes())?;
            let done = stat_at(&dir, &child_name).and_then(|found| {
                if found.directory {
                    pending.push((child_name.clone(), found.identity));
                }
                match &mut self.act {
                    Act::Observe(inventory) => inventory.see(&found),
                    Act::Remove(_) if found.directory => {}
                    Act::Remove(tally) => {
                        unlink_at(&dir, &child_name, 0)?;
                        tally.removed(found.releasable());
                    }
                }
                Ok(())
            });
            match done {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    let error = below("cannot remove", &self.at(&name).join(&child), &e);
                    self.failed(error)?;
                }
            }
        }
        if let Some(oldest) = self.stack.len().checked_sub(OPEN_FRAMES) {
            self.stack[oldest].dir = None;
        }
        self.stack.push(Frame {
            name,
            identity: entry.identity,
            bytes: entry.bytes,
            dir: Some(dir),
            pending,
        });
        Ok(())
    }

    /// Empty the entered root, then remove it from `parent`; without one the
    /// root stays.
    fn run(mut self, parent: Option<&File>) -> io::Result<()> {
        while let Some(frame) = self.stack.last_mut() {
            if let Some((name, identity)) = frame.pending.pop() {
                let opened = open_same(self.top_dir()?, &name, identity).and_then(|child| {
                    let entry = Entry::of(&child.metadata()?);
                    Ok((child, entry))
                });
                match opened {
                    Ok((child, entry)) => self.enter(name, &entry, child, None)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        let error = below("cannot open", &self.at(&name), &e);
                        self.failed(error)?;
                    }
                }
                continue;
            }
            let Some(done) = self.stack.pop() else { break };
            let holder = if self.stack.is_empty() {
                match parent {
                    Some(parent) => parent,
                    None => return Ok(()),
                }
            } else {
                self.reopen_top(&done)?;
                self.top_dir()?
            };
            let Act::Remove(tally) = &self.act else {
                continue;
            };
            // Another directory under this name is not the one emptied.
            let removed = stat_at(holder, &done.name).and_then(|found| {
                if found.identity != done.identity {
                    return Err(changed());
                }
                unlink_at(holder, &done.name, libc::AT_REMOVEDIR)
            });
            match removed {
                Ok(()) => tally.removed(done.bytes),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(below("cannot remove", &self.at(&done.name), &e)),
            }
        }
        Ok(())
    }

    fn top_dir(&self) -> io::Result<&File> {
        self.stack
            .last()
            .and_then(|frame| frame.dir.as_ref())
            .ok_or_else(|| io::Error::other("the removal lost its place in the tree"))
    }

    /// Give the newest frame its descriptor back, through its child `from`.
    fn reopen_top(&mut self, from: &Frame) -> io::Result<()> {
        if let (Some(frame), Some(child)) = (self.stack.last_mut(), &from.dir)
            && frame.dir.is_none()
        {
            match open_same(child, c"..", frame.identity) {
                Ok(up) => frame.dir = Some(up),
                Err(e) => return Err(below("cannot leave", &self.at(&from.name), &e)),
            }
        }
        Ok(())
    }
}

/// What the walk needs of one directory entry.
struct Entry {
    identity: Identity,
    bytes: u64,
    links: u64,
    directory: bool,
    link: bool,
}

impl Entry {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            identity: (meta.dev(), meta.ino()),
            bytes: allocated(meta.blocks()),
            links: meta.nlink(),
            directory: meta.is_dir(),
            link: meta.is_symlink(),
        }
    }

    fn releasable(&self) -> u64 {
        if self.directory || self.links <= 1 {
            self.bytes
        } else {
            0
        }
    }
}

fn list(dir: &File) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(fd_path(dir))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

fn fd_path(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

/// An error inside the tree. `NotFound` would read as an absent operand.
fn below(action: &str, path: &Path, error: &io::Error) -> io::Error {
    let kind = match error.kind() {
        io::ErrorKind::NotFound => io::ErrorKind::Other,
        kind => kind,
    };
    io::Error::new(
        kind,
        format!("{action} {}: {error}", crate::output::path(path)),
    )
}

fn changed() -> io::Error {
    io::Error::other("another directory took its name meanwhile")
}

/// Open a listed directory and check that it is still the one listed, before
/// anything in it is touched.
fn open_same(parent: &File, name: &CStr, identity: Identity) -> io::Result<File> {
    let dir = open_at(parent, name)?;
    if Entry::of(&dir.metadata()?).identity == identity {
        Ok(dir)
    } else {
        Err(changed())
    }
}

fn open_at(parent: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: open_how contains only integers, for which zero is valid.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags =
        u64::try_from(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .map_err(io::Error::other)?;
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: a live parent fd, a component as a C string and a sized open_how.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &raw const how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return Err(match error.raw_os_error() {
            Some(libc::EXDEV) => io::Error::other("refusing to remove across a mount"),
            Some(libc::ENOSYS) => io::Error::other("removing a tree requires Linux openat2"),
            _ => error,
        });
    }
    let fd = libc::c_int::try_from(fd).map_err(io::Error::other)?;
    // SAFETY: the successful syscall returned a fresh owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Asked of the descriptor, so `NotFound` can only mean the entry.
fn stat_at(parent: &File, name: &CStr) -> io::Result<Entry> {
    // SAFETY: zeroed is a valid `stat`, which the call overwrites on success.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor, a C string and a live `stat`.
    let rc = unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = st.st_mode & libc::S_IFMT;
    #[allow(clippy::useless_conversion)] // the link count's width varies by target
    let links = u64::from(st.st_nlink);
    Ok(Entry {
        identity: (st.st_dev, st.st_ino),
        bytes: allocated(u64::try_from(st.st_blocks).unwrap_or(0)),
        links,
        directory: kind == libc::S_IFDIR,
        link: kind == libc::S_IFLNK,
    })
}

fn unlink_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: the directory descriptor and C string are live for the syscall.
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
#[path = "removal_tests.rs"]
mod tests;
