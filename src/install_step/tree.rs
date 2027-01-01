//! The installed-tree primitives: the fingerprint that is a copy step's
//! ownership evidence, the staging copy, and the removal of a retired tree.
//!
//! The fingerprint is SHA-256 over a versioned, length-delimited encoding of
//! the tree's protected representation: each entry's raw relative path bytes,
//! its type (regular file or directory), its permission bits, and a file's
//! length and bytes. The root is an entry with an empty path, so a lone file
//! and a directory hash through the same rule. Entries go depth first, each
//! directory's children in raw byte order. Ownership, timestamps, xattrs and
//! hard links are not part of the representation. Any other object type is not
//! hashed at all - it is reported as foreign, without being opened, since no
//! payload brokkr publishes can contain one.
//!
//! Every walk goes through opened directories ([`super::fs`]): each child is
//! opened without following a link and checked to be the entry that was
//! listed, so a renamed or swapped ancestor cannot redirect a read, a copy or
//! a removal. A tree never crosses a mount: every object must sit on the
//! mount of the directory holding the tree's root, or it is foreign to the
//! fingerprint, refuses staging and stops removal. Without that, a bind mount
//! inside a displaced tree, with the same content, would pass the fingerprint
//! and removal would delete its backing tree. Depth is capped at
//! [`MAX_DEPTH`] levels below the root in all three walks, so staging never
//! accepts a tree its own cleanup cannot remove, and the descriptors a walk
//! holds (one per level, two while staging) stay bounded.

use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::fs::{Dir, Stat};
use crate::error::DevError;
use crate::preflight::digest::Sha256State as Sha256;

pub(super) const FORMAT: &[u8] = b"brokkr install tree v1\0";

/// The deepest a payload may nest below its root.
pub(super) const MAX_DEPTH: usize = 256;

/// What sits at a path, as the fingerprint sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Observed {
    Absent,
    /// Regular files and directories only; the digest in lowercase hex.
    Tree(String),
    /// The first object of another type (a symlink, fifo, socket or device),
    /// a file that changed between listing and opening, or a mount.
    Foreign(PathBuf),
}

impl Observed {
    /// The observation an expected fingerprint (`None` for "nothing there")
    /// corresponds to.
    pub(super) fn expected(fingerprint: Option<&str>) -> Self {
        fingerprint.map_or(Self::Absent, |f| Self::Tree(f.to_owned()))
    }
}

fn too_deep(path: &Path) -> std::io::Error {
    std::io::Error::other(format!(
        "{} nests deeper than {MAX_DEPTH} levels, which a copy step does not handle",
        crate::output::path(path)
    ))
}

fn at(what: &str, path: &Path, e: &std::io::Error) -> std::io::Error {
    std::io::Error::new(
        e.kind(),
        format!("{what} {}: {e}", crate::output::path(path)),
    )
}

/// Open the child directory `name` of `dir`, listed as `listed`, and confirm
/// it is that object on mount `mnt`. `None` when it is not.
fn child_dir(dir: &Dir, name: &OsStr, listed: &Stat, mnt: u64) -> std::io::Result<Option<Dir>> {
    let child = match dir.child(name) {
        Ok(child) => child,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP)) => return Ok(None),
        Err(e) => return Err(at("cannot open", &dir.join(name), &e)),
    };
    let id = child
        .ident()
        .map_err(|e| at("cannot inspect", child.path(), &e))?;
    Ok((id.object() == listed.object() && id.mnt == mnt).then_some(child))
}

/// Fingerprint the entry `name` of `dir`. Any read error, or a file whose
/// length changes while it is read, is an error rather than an observation:
/// a fingerprint that might be wrong must never authorize a replacement.
pub(super) fn observe(dir: &Dir, name: &OsStr) -> std::io::Result<Observed> {
    let Some(stat) = dir
        .stat_at(name)
        .map_err(|e| at("cannot inspect", &dir.join(name), &e))?
    else {
        return Ok(Observed::Absent);
    };
    let mnt = dir
        .ident()
        .map_err(|e| at("cannot inspect", dir.path(), &e))?
        .mnt;
    let mut hasher = Sha256::new();
    hasher.update(FORMAT);
    if let Some(foreign) = walk(dir, name, b"", &stat, mnt, 0, &mut hasher)? {
        return Ok(Observed::Foreign(foreign));
    }
    Ok(Observed::Tree(hasher.finish().to_string()))
}

/// The lowercase-hex SHA-256 of `bytes`.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finish().to_string()
}

fn header(hasher: &mut Sha256, rel: &[u8], kind: u8, mode: u32) {
    hasher.update(&(rel.len() as u64).to_le_bytes());
    hasher.update(rel);
    hasher.update(&[kind]);
    hasher.update(&mode.to_le_bytes());
}

fn walk(
    dir: &Dir,
    name: &OsStr,
    rel: &[u8],
    stat: &Stat,
    mnt: u64,
    depth: usize,
    hasher: &mut Sha256,
) -> std::io::Result<Option<PathBuf>> {
    let path = dir.join(name);
    if depth > MAX_DEPTH {
        return Err(too_deep(&path));
    }
    if stat.is_file() {
        header(hasher, rel, b'f', stat.perm());
        let Some(file) = dir
            .open_file(name, stat, mnt)
            .map_err(|e| at("cannot open", &path, &e))?
        else {
            return Ok(Some(path));
        };
        return hash_file(file, &path, hasher);
    }
    if !stat.is_dir() {
        return Ok(Some(path));
    }
    let Some(child) = child_dir(dir, name, stat, mnt)? else {
        return Ok(Some(path));
    };
    header(hasher, rel, b'd', stat.perm());
    for entry in child.entries().map_err(|e| at("cannot list", &path, &e))? {
        let Some(entry_stat) = child
            .stat_at(&entry)
            .map_err(|e| at("cannot inspect", &child.join(&entry), &e))?
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "{} vanished while it was read",
                    crate::output::path(&child.join(&entry))
                ),
            ));
        };
        let mut child_rel = rel.to_vec();
        if !child_rel.is_empty() {
            child_rel.push(b'/');
        }
        child_rel.extend_from_slice(std::os::unix::ffi::OsStrExt::as_bytes(entry.as_os_str()));
        if let Some(foreign) = walk(
            &child,
            &entry,
            &child_rel,
            &entry_stat,
            mnt,
            depth + 1,
            hasher,
        )? {
            return Ok(Some(foreign));
        }
    }
    Ok(None)
}

/// Hash an opened regular file's length and bytes.
fn hash_file(
    mut file: std::fs::File,
    path: &Path,
    hasher: &mut Sha256,
) -> std::io::Result<Option<PathBuf>> {
    let len = file
        .metadata()
        .map_err(|e| at("cannot inspect", path, &e))?
        .len();
    hasher.update(&len.to_le_bytes());
    let mut buf = vec![0u8; 64 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
        let got = file
            .read(&mut buf[..want])
            .map_err(|e| at("cannot read", path, &e))?;
        if got == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("{} shrank while it was read", crate::output::path(path)),
            ));
        }
        hasher.update(&buf[..got]);
        remaining -= got as u64;
    }
    if file
        .read(&mut buf[..1])
        .map_err(|e| at("cannot read", path, &e))?
        != 0
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} grew while it was read", crate::output::path(path)),
        ));
    }
    Ok(None)
}

fn refused(msg: String) -> DevError {
    DevError::Refused(msg)
}

fn io_err(e: std::io::Error) -> DevError {
    DevError::Io(e)
}

/// Copy the entry `src_name` of `src` to the absent entry `dst_name` of
/// `dst`: regular files and directories only, permission bits carried over,
/// every file and directory fsynced. Directories are created owner-writable
/// and get their final mode only after their children are in, so a
/// read-only source directory still stages. A symlink, special file or mount
/// anywhere in the source refuses the copy, and so does meeting the
/// directory `forbidden` (the staging container: a source that contains its
/// own destination, through a bind mount, would copy into itself).
pub(super) fn stage(
    src: &Dir,
    src_name: &OsStr,
    dst: &Dir,
    dst_name: &OsStr,
    forbidden: (u64, u64),
) -> Result<(), DevError> {
    let mnt = src
        .ident()
        .map_err(|e| io_err(at("cannot inspect", src.path(), &e)))?
        .mnt;
    stage_at(src, src_name, dst, dst_name, mnt, forbidden, 0)
}

fn foreign_source(path: &Path) -> DevError {
    refused(format!(
        "{} is a symlink, special file or mount, or changed while it was copied; an install payload \
         holds regular files and directories of one mount only",
        crate::output::path(path)
    ))
}

fn stage_at(
    src: &Dir,
    src_name: &OsStr,
    dst: &Dir,
    dst_name: &OsStr,
    mnt: u64,
    forbidden: (u64, u64),
    depth: usize,
) -> Result<(), DevError> {
    let path = src.join(src_name);
    let out = dst.join(dst_name);
    let stat = src
        .stat_at(src_name)
        .map_err(|e| io_err(at("cannot inspect", &path, &e)))?
        .ok_or_else(|| {
            refused(format!(
                "{} vanished while it was copied",
                crate::output::path(&path)
            ))
        })?;
    if depth > MAX_DEPTH {
        return Err(io_err(too_deep(&path)));
    }
    if stat.is_file() {
        let Some(mut input) = src
            .open_file(src_name, &stat, mnt)
            .map_err(|e| io_err(at("cannot open", &path, &e)))?
        else {
            return Err(foreign_source(&path));
        };
        let mut output = dst
            .create_file(dst_name)
            .map_err(|e| io_err(at("cannot create", &out, &e)))?;
        std::io::copy(&mut input, &mut output).map_err(|e| io_err(at("cannot copy", &path, &e)))?;
        use std::os::unix::fs::PermissionsExt as _;
        output
            .set_permissions(std::fs::Permissions::from_mode(stat.perm()))
            .map_err(|e| io_err(at("cannot set the mode of", &out, &e)))?;
        return super::fs::sync_file(&output).map_err(|e| io_err(at("cannot fsync", &out, &e)));
    }
    if !stat.is_dir() {
        return Err(foreign_source(&path));
    }
    let Some(child) = child_dir(src, src_name, &stat, mnt).map_err(io_err)? else {
        return Err(foreign_source(&path));
    };
    if stat.object() == forbidden {
        return Err(refused(format!(
            "{} contains the staging directory beside the destination, so the destination lies inside \
             the source (through a bind mount)",
            crate::output::path(&path)
        )));
    }
    dst.mkdir(dst_name, 0o700)
        .map_err(|e| io_err(at("cannot create", &out, &e)))?;
    let made = dst
        .child(dst_name)
        .map_err(|e| io_err(at("cannot open", &out, &e)))?;
    // The output stays on its parent's mount, so nothing is written through
    // a mount placed over a directory just made.
    let same_mount = match (made.ident(), dst.ident()) {
        (Ok(a), Ok(b)) => a.mnt == b.mnt,
        (Err(e), _) | (_, Err(e)) => return Err(io_err(at("cannot inspect", &out, &e))),
    };
    if !same_mount {
        return Err(refused(format!(
            "{} is a mount point; staging does not write through it",
            crate::output::path(&out)
        )));
    }
    for entry in child
        .entries()
        .map_err(|e| io_err(at("cannot list", &path, &e)))?
    {
        stage_at(&child, &entry, &made, &entry, mnt, forbidden, depth + 1)?;
    }
    // Applied and synced through a readable description opened while the
    // directory is still owner-accessible, so the mode the fingerprint
    // records is durable too.
    made.set_mode_and_sync(stat.perm())
        .map_err(|e| io_err(at("cannot set the mode of", &out, &e)))
}

/// Remove the entry `name` of `dir` by the rules of [`remove_at`].
#[cfg(test)]
pub(super) fn remove(dir: &Dir, name: &OsStr) -> std::io::Result<()> {
    let mnt = dir
        .ident()
        .map_err(|e| at("cannot inspect", dir.path(), &e))?
        .mnt;
    remove_at(dir, name, mnt, 0)
}

/// Remove every entry of the already verified container `dir`, by the rules
/// of [`remove_at`]; its entries are one level deep, like a payload root.
pub(super) fn clear(dir: &Dir) -> std::io::Result<()> {
    let mnt = dir
        .ident()
        .map_err(|e| at("cannot inspect", dir.path(), &e))?
        .mnt;
    if dir.stat()?.perm() & 0o700 != 0o700 {
        dir.grant_owner()
            .map_err(|e| at("cannot set the mode of", dir.path(), &e))?;
    }
    for entry in dir
        .entries()
        .map_err(|e| at("cannot list", dir.path(), &e))?
    {
        remove_at(dir, &entry, mnt, 1)?;
    }
    Ok(())
}

/// Remove the entry `name` of `dir`, granting the owner rwx on each
/// directory first, since a staged read-only directory cannot have its
/// entries unlinked. Never follows a link and never crosses a mount: a
/// directory on another mount than `mnt` stops the removal with an error,
/// leaving what remains. Resumable: whatever an earlier, interrupted removal
/// already took counts as done.
fn remove_at(dir: &Dir, name: &OsStr, mnt: u64, depth: usize) -> std::io::Result<()> {
    let path = dir.join(name);
    let gone = |r: std::io::Result<()>| match r {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(at("cannot remove", &path, &e)),
        Ok(()) => Ok(()),
    };
    let Some(stat) = dir
        .stat_at(name)
        .map_err(|e| at("cannot inspect", &path, &e))?
    else {
        return Ok(());
    };
    // Depth counts from the payload, one level below the container.
    if depth > MAX_DEPTH + 1 {
        return Err(too_deep(&path));
    }
    if !stat.is_dir() {
        // A regular file bind-mounted here is refused by the kernel (EBUSY),
        // so unlinking an entry never reaches another mount's data.
        return gone(dir.unlink(name));
    }
    let Some(child) = child_dir(dir, name, &stat, mnt)? else {
        return Err(std::io::Error::other(format!(
            "{} is a mount or changed while it was removed; left in place",
            crate::output::path(&path)
        )));
    };
    if stat.perm() & 0o700 != 0o700 {
        child
            .grant_owner()
            .map_err(|e| at("cannot set the mode of", &path, &e))?;
    }
    for entry in child.entries().map_err(|e| at("cannot list", &path, &e))? {
        remove_at(&child, &entry, mnt, depth + 1)?;
    }
    gone(dir.rmdir(name))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn scratch(name: &str) -> Dir {
        Dir::open(&crate::test_scratch::SCRATCH.dir("install_step_tree", name)).unwrap()
    }

    fn tree_of(dir: &Dir, name: &str) -> String {
        match observe(dir, OsStr::new(name)).unwrap() {
            Observed::Tree(digest) => digest,
            other => panic!("expected a tree at {name}, got {other:?}"),
        }
    }

    const NONE: (u64, u64) = (u64::MAX, u64::MAX);

    #[test]
    fn a_staged_copy_fingerprints_like_its_source_even_when_read_only() {
        let dir = scratch("staged_copy");
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("assets")).unwrap();
        std::fs::write(src.join("SKILL.md"), "body").unwrap();
        std::fs::write(src.join("assets/hook.sh"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            src.join("assets/hook.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(src.join("assets"), std::fs::Permissions::from_mode(0o555))
            .unwrap();

        let staged = stage(&dir, OsStr::new("src"), &dir, OsStr::new("dst"), NONE);
        let fingerprints = (
            observe(&dir, OsStr::new("src")),
            observe(&dir, OsStr::new("dst")),
        );
        let hook = std::fs::metadata(dir.path().join("dst/assets/hook.sh"));
        let removed = remove(&dir, OsStr::new("dst"));
        // Restored before any assertion, so a failure cannot leave a
        // read-only directory the next run's scratch reset trips over.
        std::fs::set_permissions(src.join("assets"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        staged.unwrap();
        let (src_fp, dst_fp) = (fingerprints.0.unwrap(), fingerprints.1.unwrap());
        assert!(matches!(src_fp, Observed::Tree(_)));
        assert_eq!(src_fp, dst_fp);
        assert_eq!(hook.unwrap().permissions().mode() & 0o777, 0o755);
        removed.unwrap();
        assert_eq!(observe(&dir, OsStr::new("dst")).unwrap(), Observed::Absent);
    }

    #[test]
    fn content_mode_and_names_all_change_the_fingerprint() {
        let dir = scratch("fingerprint_inputs");
        let a = dir.path().join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("f"), "x").unwrap();
        let base = tree_of(&dir, "a");

        std::fs::write(a.join("f"), "y").unwrap();
        let content = tree_of(&dir, "a");
        assert_ne!(base, content);

        std::fs::set_permissions(a.join("f"), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_ne!(content, tree_of(&dir, "a"));

        std::fs::write(a.join("g"), "").unwrap();
        let added = tree_of(&dir, "a");
        std::fs::remove_file(a.join("g")).unwrap();
        assert_ne!(added, tree_of(&dir, "a"));
    }

    #[test]
    fn a_lone_file_hashes_its_bytes() {
        let dir = scratch("lone_file");
        std::fs::write(dir.path().join("one"), "a").unwrap();
        std::fs::write(dir.path().join("two"), "b").unwrap();
        assert_ne!(tree_of(&dir, "one"), tree_of(&dir, "two"));
    }

    #[test]
    fn a_symlink_is_foreign_and_refuses_staging() {
        let dir = scratch("symlink");
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", src.join("link")).unwrap();
        assert_eq!(
            observe(&dir, OsStr::new("src")).unwrap(),
            Observed::Foreign(src.join("link"))
        );
        assert!(stage(&dir, OsStr::new("src"), &dir, OsStr::new("dst"), NONE).is_err());
    }

    #[test]
    fn a_tree_deeper_than_the_cap_is_refused_and_one_at_it_round_trips() {
        let dir = scratch("depth");
        let mut deep = dir.path().join("src");
        // A file at the deepest allowed level, MAX_DEPTH below the root.
        for _ in 1..MAX_DEPTH {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f"), "x").unwrap();
        stage(&dir, OsStr::new("src"), &dir, OsStr::new("dst"), NONE).unwrap();
        assert_eq!(tree_of(&dir, "src"), tree_of(&dir, "dst"));
        remove(&dir, OsStr::new("dst")).unwrap();

        // One more level, a file inside a directory at the limit.
        std::fs::create_dir(deep.join("e")).unwrap();
        std::fs::write(deep.join("e/g"), "x").unwrap();
        assert!(observe(&dir, OsStr::new("src")).is_err());
        assert!(stage(&dir, OsStr::new("src"), &dir, OsStr::new("dst"), NONE).is_err());
        remove(&dir, OsStr::new("dst")).unwrap();
    }

    #[test]
    fn a_mount_inside_a_tree_is_foreign_to_every_walk() {
        use crate::install_step::userns;
        if !userns::inside(
            module_path!(),
            "a_mount_inside_a_tree_is_foreign_to_every_walk",
        ) {
            return;
        }
        let dir = scratch("mount_inside");
        let src = dir.path().join("src");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(src.join("bound")).unwrap();
        std::fs::create_dir_all(src.join("tmp")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep"), "k").unwrap();
        // A bind mount of the same filesystem: the device matches, only the
        // mount id tells it apart.
        userns::bind(&elsewhere, &src.join("bound")).unwrap();
        assert_eq!(
            observe(&dir, OsStr::new("src")).unwrap(),
            Observed::Foreign(src.join("bound"))
        );
        let msg = stage(&dir, OsStr::new("src"), &dir, OsStr::new("dst"), NONE)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("mount"), "{msg}");
        remove(&dir, OsStr::new("dst")).unwrap();
        let msg = remove(&dir, OsStr::new("src")).unwrap_err().to_string();
        assert!(msg.contains("is a mount"), "{msg}");
        assert!(
            elsewhere.join("keep").exists(),
            "nothing is removed through it"
        );
        userns::unmount(&src.join("bound")).unwrap();

        // Another filesystem altogether.
        userns::tmpfs(&src.join("tmp"), "").unwrap();
        assert_eq!(
            observe(&dir, OsStr::new("src")).unwrap(),
            Observed::Foreign(src.join("tmp"))
        );
        userns::unmount(&src.join("tmp")).unwrap();
        assert!(matches!(
            observe(&dir, OsStr::new("src")).unwrap(),
            Observed::Tree(_)
        ));
    }

    #[test]
    fn staging_refuses_a_source_that_contains_the_forbidden_directory() {
        let dir = scratch("forbidden");
        std::fs::create_dir_all(dir.path().join("src/inner")).unwrap();
        let inner = std::fs::metadata(dir.path().join("src/inner")).unwrap();
        use std::os::unix::fs::MetadataExt as _;
        let msg = stage(
            &dir,
            OsStr::new("src"),
            &dir,
            OsStr::new("dst"),
            (inner.dev(), inner.ino()),
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains("contains the staging directory"), "{msg}");
    }
}
