//! Resolve reservation paths component by component from an explicit base.
//! Keep lexical and resolved spellings, the traversal dependencies, and the
//! identities along the walk. Existing entries use descriptor-relative
//! lookups. Missing suffixes are prospective spellings for future outputs.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Both forms of one path, and its traversal dependencies.
#[derive(Debug, Clone)]
pub(crate) struct Spelled {
    pub(crate) lexical: PathBuf,
    pub(crate) resolved: PathBuf,
    /// Each traversed symlink or existing directory exited by .., as the path of the entry
    /// itself: removing one, or a directory holding one, cuts the path as
    /// surely as removing its end.
    pub(crate) via: Vec<PathBuf>,
    pub(super) identity: Identity,
    pin: Option<Arc<File>>,
    missing_parent: Option<Arc<File>>,
}

type Inode = (u64, u64);

/// A path in a lease record: a JSON string when it is UTF-8, else its native
/// bytes in serde's `OsString` form. A plain `PathBuf` field would refuse to
/// serialize the second kind, and with it the whole lease.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum WirePath {
    Text(String),
    Native(OsString),
}

impl From<&Path> for WirePath {
    fn from(path: &Path) -> Self {
        path.to_str().map_or_else(
            || Self::Native(path.as_os_str().to_owned()),
            |text| Self::Text(text.to_owned()),
        )
    }
}

impl From<WirePath> for PathBuf {
    fn from(path: WirePath) -> Self {
        match path {
            WirePath::Text(text) => text.into(),
            WirePath::Native(native) => native.into(),
        }
    }
}

/// `#[serde(with)]` for one recorded path.
pub(super) mod wire_path {
    use super::{Path, PathBuf, WirePath};
    use serde::{Deserialize as _, Deserializer, Serialize as _, Serializer};

    pub(in crate::reservations) fn serialize<S: Serializer>(
        path: &Path,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        WirePath::from(path).serialize(serializer)
    }

    pub(in crate::reservations) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        WirePath::deserialize(deserializer).map(PathBuf::from)
    }
}

/// `#[serde(with)]` for a list of recorded paths.
pub(super) mod wire_paths {
    use super::{PathBuf, WirePath};
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub(in crate::reservations) fn serialize<S: Serializer>(
        paths: &[PathBuf],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(paths.iter().map(|path| WirePath::from(path.as_path())))
    }

    pub(in crate::reservations) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<PathBuf>, D::Error> {
        Vec::<WirePath>::deserialize(deserializer)
            .map(|paths| paths.into_iter().map(PathBuf::from).collect())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Identity {
    ancestors: Vec<Inode>,
    #[serde(with = "wire_path")]
    missing: PathBuf,
    // The wire name predates directory dependencies.
    links: Vec<Inode>,
}

impl Identity {
    pub(super) fn is_empty(&self) -> bool {
        self.ancestors.is_empty()
    }

    pub(super) fn created(&mut self, id: Inode) {
        self.ancestors.push(id);
        self.missing.clear();
    }

    fn contains(&self, other: &Self, other_path: &Path) -> bool {
        let Some(id) = self.ancestors.last() else {
            return false;
        };
        // Each recorded identity corresponds to a component of the resolved
        // spelling, with the root counting as its first component.
        other.ancestors.iter().enumerate().any(|(index, ancestor)| {
            if ancestor != id {
                return false;
            }
            let mut suffix = other_path.components();
            suffix.nth(index);
            suffix.as_path().starts_with(&self.missing)
        })
    }

    fn cuts_traversal(&self, other: &Self) -> bool {
        self.missing.as_os_str().is_empty()
            && self
                .ancestors
                .last()
                .is_some_and(|id| other.links.contains(id))
    }
}

impl Spelled {
    /// Spell `path`, relative paths against `cwd`.
    pub(crate) fn of(path: &Path, cwd: &Path) -> io::Result<Self> {
        if path.is_absolute() {
            return resolve(path);
        }
        if !cwd.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path base must be absolute",
            ));
        }
        resolve(&cwd.join(path))
    }

    /// Spell an already absolute path recorded earlier.
    pub(super) fn recorded(
        lexical: PathBuf,
        resolved: PathBuf,
        via: Vec<PathBuf>,
        identity: Identity,
    ) -> Self {
        Self {
            lexical,
            resolved,
            via,
            identity,
            pin: None,
            missing_parent: None,
        }
    }

    pub(super) fn pin(&self) -> io::Result<&File> {
        self.pin
            .as_deref()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    pub(super) fn new_entry_parent(&self) -> io::Result<&File> {
        self.missing_parent.as_deref().ok_or_else(|| {
            io::Error::other("a new entry requires a pinned parent and an absent name")
        })
    }

    /// Recheck the pathname at a boundary which still takes names, such
    /// as handing the input to a child in argv.
    pub(super) fn verify(&self, path: &Path) -> io::Result<()> {
        use super::store::identity_of;
        let named = std::fs::metadata(path)?;
        if identity_of(&named) != identity_of(&self.pin()?.metadata()?) {
            return Err(io::Error::other(
                "the path no longer names the admitted input",
            ));
        }
        Ok(())
    }

    pub(super) fn open_regular(&self) -> io::Result<File> {
        use crate::fs_probe::{PathPin, Pinned, ProcRoot};
        match PathPin::from_file(self.pin()?.try_clone()?).inspect()? {
            Pinned::Regular(pin) => pin
                .reopen_verified(&ProcRoot::acquire()?)
                .map(|(file, _)| file),
            Pinned::Other(_) => Err(io::Error::other("the admitted path is not a regular file")),
        }
    }

    /// A replacement of a regular entry writes a fresh inode at this name.
    /// Preserve the parent and its suffix, so aliases of the old file do
    /// not make this look like a write through the old inode. Preserve
    /// resolution through symlinks for the iteration's read-only veto.
    pub(super) fn replacing_entry(mut self, path: &Path) -> io::Result<Self> {
        use super::store::identity_of;
        let entry = match std::fs::symlink_metadata(path) {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(self),
            Err(e) => return Err(e),
        };
        if entry.is_file()
            && self.identity.missing.as_os_str().is_empty()
            && self.identity.ancestors.last() == Some(&identity_of(&entry))
            && let Some(name) = self.resolved.file_name()
        {
            self.identity.ancestors.pop();
            self.identity.missing.push(name);
        }
        Ok(self)
    }

    /// Atomic replacement has already removed the old leaf from this walk.
    pub(super) fn existing_inode(&self) -> Option<Inode> {
        if self.identity.missing.as_os_str().is_empty() {
            self.identity.ancestors.last().copied()
        } else {
            None
        }
    }

    pub(super) fn contains_resolved(&self, other: &Self) -> bool {
        // A recorded existing owner requires its original identity. Legacy
        // and prospective paths have only the recorded spelling to compare.
        if self.identity.missing.as_os_str().is_empty() && !self.identity.is_empty() {
            return self.identity.contains(&other.identity, &other.resolved);
        }
        other.resolved.starts_with(&self.resolved)
    }

    /// Whether either path's forms equal, contain or enclose the other's, or
    /// one encloses an entry the other's traversal needs.
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        let mine = [&self.lexical, &self.resolved];
        let theirs = [&other.lexical, &other.resolved];
        let ends = mine
            .iter()
            .any(|a| theirs.iter().any(|b| a.starts_with(b) || b.starts_with(a)));
        let cuts = |forms: &[&PathBuf; 2], links: &[PathBuf]| {
            links
                .iter()
                .any(|link| forms.iter().any(|form| link.starts_with(form)))
        };
        ends || cuts(&theirs, &self.via)
            || cuts(&mine, &other.via)
            || self.identity.contains(&other.identity, &other.resolved)
            || other.identity.contains(&self.identity, &self.resolved)
            || self.identity.cuts_traversal(&other.identity)
            || other.identity.cuts_traversal(&self.identity)
    }
}

/// `.` dropped and `..` popping its textual parent.
fn lexical(absolute: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The components a walk looks up: names and `..`.
fn steps(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|part| match part {
            Component::ParentDir | Component::Normal(_) => Some(part.as_os_str().to_owned()),
            _ => None,
        })
        .collect()
}

/// Walk existing components through pinned parents. Once a missing suffix
/// has been popped, resume lookups from the last existing directory.
fn resolve(absolute: &Path) -> io::Result<Spelled> {
    use super::store::identity_of;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut pending = steps(absolute);
    let root = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open("/")?;
    let mut ids = vec![identity_of(&root.metadata()?)];
    let mut pins = vec![root];
    let mut out = PathBuf::from("/");
    let mut missing = PathBuf::new();
    let mut via = Vec::new();
    let mut links = Vec::new();
    let mut symlinks = 0;
    while let Some(name) = pending.pop_front() {
        if name == ".." {
            if !missing.pop() && pins.len() > 1 {
                via.push(out.clone());
                links.extend(&ids);
                pins.pop();
                ids.pop();
            }
            out.pop();
            continue;
        }
        if !missing.as_os_str().is_empty() {
            missing.push(&name);
            out.push(&name);
            continue;
        }
        let parent = pins
            .last()
            .ok_or_else(|| io::Error::other("missing root descriptor"))?;
        let name_c = CString::new(name.as_bytes())?;
        match pin_at(parent, &name_c) {
            Ok(file) => {
                let meta = file.metadata()?;
                if meta.is_symlink() {
                    symlinks += 1;
                    if symlinks > 40 {
                        return Err(io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    let target = read_link(&file)?;
                    via.push(out.join(&name));
                    links.extend(&ids);
                    links.push(identity_of(&meta));
                    if target.is_absolute() {
                        pins.truncate(1);
                        ids.truncate(1);
                        out = PathBuf::from("/");
                    }
                    let mut target_steps = steps(&target);
                    target_steps.append(&mut pending);
                    pending = target_steps;
                } else {
                    if !meta.is_dir() && !pending.is_empty() {
                        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
                    }
                    ids.push(identity_of(&meta));
                    pins.push(file);
                    out.push(name);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing.push(&name);
                out.push(name);
            }
            Err(e) => return Err(e),
        }
    }
    let mut last = pins.pop().map(Arc::new);
    let pin = if missing.as_os_str().is_empty() {
        last.take()
    } else {
        None
    };
    let missing_parent = if missing.components().count() == 1 {
        last
    } else {
        None
    };
    Ok(Spelled {
        lexical: lexical(absolute),
        resolved: out,
        via,
        pin,
        missing_parent,
        identity: Identity {
            ancestors: ids,
            missing,
            links,
        },
    })
}

pub(super) fn pin_at(parent: &File, name: &CStr) -> io::Result<File> {
    // SAFETY: the parent descriptor and name are valid throughout the call.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_link(link: &File) -> io::Result<PathBuf> {
    // Linux filesystem and procfs symlink targets fit in PATH_MAX.
    let mut buf = [0_u8; libc::PATH_MAX as usize];
    // SAFETY: the link was opened with O_PATH | O_NOFOLLOW and the buffer is writable.
    let len = unsafe {
        libc::readlinkat(
            link.as_raw_fd(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
    if len == buf.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    Ok(PathBuf::from(OsString::from_vec(buf[..len].to_vec())))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn popped_directories_are_dependencies_only() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "popped");
        std::fs::create_dir_all(root.join("group/helper")).unwrap();
        std::fs::write(root.join("input"), b"").unwrap();
        let target = "group/helper/../../input";
        std::os::unix::fs::symlink(target, root.join("alias")).unwrap();
        let spell = |name: &str| Spelled::of(Path::new(name), &root).unwrap();
        for input in [spell(target), spell("alias")] {
            let helper = spell("group/helper");
            assert!(input.overlaps(&helper));
            assert!(spell("group").overlaps(&input));
            assert!(!input.overlaps(&spell("group/sibling")));
            assert!(!helper.contains_resolved(&input));
        }
    }

    #[test]
    fn lexical_form_folds_dots() {
        assert_eq!(
            lexical(Path::new("/w/p/a/./b/../c")),
            PathBuf::from("/w/p/a/c")
        );
        assert_eq!(lexical(Path::new("/x/../y")), PathBuf::from("/y"));
    }

    #[test]
    fn overlap_is_equality_or_containment_either_way() {
        let cwd = Path::new("/");
        let dir = Spelled::of(Path::new("/nonexistent-brokkr/a"), cwd).unwrap();
        let inside = Spelled::of(Path::new("/nonexistent-brokkr/a/b.pbf"), cwd).unwrap();
        let sibling = Spelled::of(Path::new("/nonexistent-brokkr/ab"), cwd).unwrap();
        assert!(dir.overlaps(&inside) && inside.overlaps(&dir));
        assert!(dir.overlaps(&dir));
        assert!(!dir.overlaps(&sibling), "a name prefix is not containment");
    }

    #[test]
    fn resolution_resumes_after_a_missing_suffix_is_popped() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "resume-walk");
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();

        let via = Spelled::of(Path::new("missing/deeper/../../link/output"), &root).unwrap();
        let direct = Spelled::of(Path::new("real/output"), &root).unwrap();
        assert_eq!(via.resolved, direct.resolved);
        assert!(via.overlaps(&direct));
    }

    /// A symlinked ancestor compares by where it points, for a path below it
    /// that does not exist yet, and a `..` after the link pops its target.
    #[test]
    fn symlinks_are_followed_before_parent_components_pop() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "symlink");
        let real = root.join("data").join("sub");
        std::fs::create_dir_all(&real).unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let link = work.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical_real = std::fs::canonicalize(&real).unwrap();

        let via_link = Spelled::of(&link.join("out.pbf"), &root).unwrap();
        let direct = Spelled::of(&real.join("out.pbf"), &root).unwrap();
        assert!(via_link.overlaps(&direct));
        assert_eq!(via_link.resolved, canonical_real.join("out.pbf"));

        // `link/../out.pbf` is `data/out.pbf`, beside the link's target.
        let popped = Spelled::of(&link.join("..").join("out.pbf"), &root).unwrap();
        let beside_target = Spelled::of(&root.join("data").join("out.pbf"), &root).unwrap();
        assert_eq!(popped.resolved, beside_target.resolved);
        assert!(popped.overlaps(&beside_target));
    }

    /// A path through a chain of links is cut by removing the directory
    /// holding an intermediate link, though neither end is inside it.
    #[test]
    fn removing_an_intermediate_link_overlaps_the_path_through_it() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "symlink-chain");
        let data = root.join("data").join("sub");
        std::fs::create_dir_all(&data).unwrap();
        let aliases = root.join("aliases");
        std::fs::create_dir_all(&aliases).unwrap();
        std::os::unix::fs::symlink(&data, aliases.join("second")).unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(aliases.join("second"), work.join("link")).unwrap();

        let input = Spelled::of(&work.join("link").join("in.pbf"), &root).unwrap();
        assert!(
            input.via.iter().any(|v| v.ends_with("work/link")),
            "{:?}",
            input.via
        );
        assert!(
            input.via.iter().any(|v| v.ends_with("aliases/second")),
            "{:?}",
            input.via
        );
        let removal = Spelled::of(&aliases, &root).unwrap();
        assert!(input.overlaps(&removal) && removal.overlaps(&input));
        let unrelated = Spelled::of(&root.join("other"), &root).unwrap();
        assert!(!input.overlaps(&unrelated));
    }

    /// A link inside a link target's parent directories is recorded too:
    /// `work/link -> parents/parent/sub`, `parents/parent -> data`.
    #[test]
    fn a_link_in_a_targets_parent_is_part_of_the_path() {
        let root = crate::test_scratch::SCRATCH.dir("reservations", "symlink-parent");
        let data = root.join("data").join("sub");
        std::fs::create_dir_all(&data).unwrap();
        let parents = root.join("parents");
        std::fs::create_dir_all(&parents).unwrap();
        std::os::unix::fs::symlink(root.join("data"), parents.join("parent")).unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(parents.join("parent").join("sub"), work.join("link")).unwrap();

        let input = Spelled::of(&work.join("link").join("in.pbf"), &root).unwrap();
        assert_eq!(
            input.resolved,
            std::fs::canonicalize(&data).unwrap().join("in.pbf")
        );
        let removal = Spelled::of(&parents, &root).unwrap();
        assert!(
            input.overlaps(&removal),
            "removing the directory holding the inner link cuts the path"
        );
    }
}
