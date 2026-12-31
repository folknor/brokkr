//! Copies of the shared libraries a detached program may load later.
//!
//! Cargo gives a program a search path into the target directory. A server
//! outlives the build, and may first load a library long after a rebuild has
//! replaced it or a cleanup has removed it. So it gets copies, in directories
//! that take the originals' places in the search path. Hard links wouldn't do:
//! a build script may rewrite a library in place.
//!
//! Only what the loader can find is copied: shared objects, links to them, and
//! `glibc-hwcaps`. A path that a program has built in isn't covered.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use crate::{Error, files};

/// The loader looks here below every directory it searches.
const HWCAPS: &str = "glibc-hwcaps";

/// Copy the libraries on `search`, a value of `LD_LIBRARY_PATH`, into numbered
/// directories in `dest`, and return the value that names those instead.
/// `None` if there is nothing to pin. Only directories inside a cache are
/// copied, which is how cargo and brokkr tag what they build in. Others keep
/// their place.
pub fn pin_libraries(search: &OsStr, dest: &Path) -> Result<Option<OsString>, Error> {
    let mut pinned = Vec::new();
    let mut any = false;
    for (index, dir) in std::env::split_paths(search).enumerate() {
        if !dir.is_absolute() || !in_cache(&dir) || !files::exists(&dir)? {
            pinned.push(dir);
            continue;
        }
        let copy = dest.join(index.to_string());
        files::create_dir_all(&copy)?;
        copy_libraries(&dir, &copy)?;
        pinned.push(copy);
        any = true;
    }
    if !any {
        return Ok(None);
    }
    std::env::join_paths(pinned).map(Some).map_err(|_| {
        Error::Refused(format!(
            "{} has a colon, which a library search path can't express",
            brokkr_paths::path(dest)
        ))
    })
}

fn in_cache(dir: &Path) -> bool {
    dir.ancestors()
        .any(|dir| fs::symlink_metadata(dir.join("CACHEDIR.TAG")).is_ok_and(|tag| tag.is_file()))
}

fn copy_libraries(from: &Path, to: &Path) -> Result<(), Error> {
    let mut todo: Vec<PathBuf> = names(from)?;
    let mut done = BTreeSet::new();
    while let Some(name) = todo.pop() {
        if !done.insert(name.clone()) {
            continue;
        }
        let source = from.join(&name);
        let Ok(meta) = fs::symlink_metadata(&source) else {
            continue;
        };
        if meta.is_dir() {
            if name.starts_with(HWCAPS) {
                todo.extend(names(&source)?.iter().map(|entry| name.join(entry)));
            }
        } else if meta.is_symlink() {
            todo.extend(link(from, to, &name)?);
        } else if meta.is_file() && loadable(&source) {
            copy(&source, &to.join(&name))?;
        }
    }
    Ok(())
}

fn names(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    Ok(files::list(dir)?
        .iter()
        .map(|entry| PathBuf::from(entry.file_name()))
        .collect())
}

/// Make the link `name` again. One that stays inside `from` is made the same,
/// and what it names is returned, to be copied too. One that leaves becomes a
/// copy of the file it leads to.
fn link(from: &Path, to: &Path, name: &Path) -> Result<Option<PathBuf>, Error> {
    let source = from.join(name);
    // A dangling link, or one to a directory, loads nothing.
    let Ok(end) = fs::canonicalize(&source) else {
        return Ok(None);
    };
    if !loadable(&end) {
        return Ok(None);
    }
    let text = fs::read_link(&source).map_err(|e| Error::io("read the link", &source, e))?;
    let place = to.join(name);
    let Some(next) = inside(name.parent().unwrap_or(Path::new("")), &text) else {
        copy(&end, &place)?;
        return Ok(None);
    };
    make_parent(&place)?;
    std::os::unix::fs::symlink(&text, &place).map_err(|e| Error::io("create", &place, e))?;
    Ok(Some(next))
}

/// Where `text` leads from `dir`, if it is relative and never climbs out.
fn inside(dir: &Path, text: &Path) -> Option<PathBuf> {
    let mut out = dir.to_owned();
    for part in text.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn copy(from: &Path, to: &Path) -> Result<(), Error> {
    make_parent(to)?;
    // A reflink where the filesystem has them, and a copy elsewhere.
    fs::copy(from, to)
        .map(drop)
        .map_err(|e| Error::io("copy", from, e))
}

fn make_parent(path: &Path) -> Result<(), Error> {
    path.parent().map_or(Ok(()), files::create_dir_all)
}

/// Whether the loader could map `path`: an ELF file of the shared type. A
/// position independent program has that type too, and names an interpreter.
/// A library may do so as well, as libc does, so then the name decides.
fn loadable(path: &Path) -> bool {
    let named = path
        .file_name()
        .is_some_and(|name| name.as_bytes().windows(3).any(|part| part == b".so"));
    elf(path).is_ok_and(|elf| elf.shared && (named || !elf.interpreter))
}

#[derive(Default)]
struct Elf {
    shared: bool,
    interpreter: bool,
}

/// The type and program headers of a 64-bit little-endian ELF file.
fn elf(path: &Path) -> io::Result<Elf> {
    const SHARED: u16 = 3;
    const INTERPRETER: [u8; 4] = [3, 0, 0, 0];
    let mut file = File::open(path)?;
    let mut header = [0; 64];
    if file.read_exact(&mut header).is_err() || !header.starts_with(b"\x7fELF\x02\x01") {
        return Ok(Elf::default());
    }
    let short = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    let mut offset = [0; 8];
    offset.copy_from_slice(&header[32..40]);
    let entry = usize::from(short(54)).max(4);
    let mut table = vec![0; entry * usize::from(short(56))];
    file.seek(io::SeekFrom::Start(u64::from_le_bytes(offset)))?;
    file.read_exact(&mut table)?;
    Ok(Elf {
        shared: short(16) == SHARED,
        interpreter: table
            .chunks_exact(entry)
            .any(|entry| entry.starts_with(&INTERPRETER)),
    })
}
