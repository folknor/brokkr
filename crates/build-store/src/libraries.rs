//! Copies of the shared libraries a detached program may load later.
//!
//! Cargo gives a program a search path into the target directory. A server
//! outlives the build, and may first load a library long after a rebuild has
//! replaced it or a cleanup has removed it. So it gets copies, in directories
//! that take the originals' places in the search path. Hard links wouldn't do:
//! a build script may rewrite a library in place.
//!
//! A directory of a unit, such as where a build script puts what it made, is
//! copied whole: a library there may find others relative to itself. A
//! profile's own directory holds every program and unit built there, so of
//! that only the shared libraries at its top are. A path that a program has
//! built in isn't covered.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use crate::{Error, files};

/// Copy the libraries on `search`, a value of `LD_LIBRARY_PATH`, into numbered
/// directories in `dest`, and return the value that names those instead.
/// `None` if there is nothing to pin. Only directories below one that cargo or
/// brokkr has tagged as its cache are copied. Others keep their place. One
/// that is missing gets an empty copy, so a later build can't fill it.
pub fn pin_libraries(search: &OsStr, dest: &Path) -> Result<Option<OsString>, Error> {
    let mut pinned = Vec::new();
    let mut any = false;
    for (index, dir) in std::env::split_paths(search).enumerate() {
        if !dir.is_absolute() || !in_cache(&dir) {
            pinned.push(dir);
            continue;
        }
        let copy = dest.join(index.to_string());
        files::create_dir_all(&copy)?;
        if of_profile(&dir)? {
            copy_libraries(&dir, &copy)?;
        } else if files::exists(&dir)? {
            let root = resolve(&dir)?;
            Tree {
                root: &root,
                within: vec![root.clone()],
            }
            .copy(Path::new(""), &root, &copy)?;
        }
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

/// Whether cargo or brokkr tagged `dir`, or a directory above it.
fn in_cache(dir: &Path) -> bool {
    dir.ancestors().any(|dir| {
        fs::read(dir.join("CACHEDIR.TAG")).is_ok_and(|tag| {
            ["created by cargo", "created by brokkr"]
                .iter()
                .any(|maker| {
                    tag.windows(maker.len())
                        .any(|part| part == maker.as_bytes())
                })
        })
    })
}

/// Whether `dir` is where a profile's builds are put, which cargo locks, or
/// the directory below it where older layouts have every library.
fn of_profile(dir: &Path) -> Result<bool, Error> {
    if files::exists(&dir.join(".cargo-lock"))? {
        return Ok(true);
    }
    match dir.parent() {
        Some(parent) if dir.file_name().is_some_and(|name| name == "deps") => {
            files::exists(&parent.join(".cargo-lock"))
        }
        _ => Ok(false),
    }
}

fn resolve(path: &Path) -> Result<PathBuf, Error> {
    fs::canonicalize(path).map_err(|e| Error::io("resolve", path, e))
}

/// Copy the shared libraries at the top of `from`, links to them as files.
fn copy_libraries(from: &Path, to: &Path) -> Result<(), Error> {
    for entry in files::list(from)? {
        let source = entry.path();
        // A dangling link loads nothing.
        let Ok(end) = fs::canonicalize(&source) else {
            continue;
        };
        let library = end.is_file()
            && loadable(&entry.file_name(), &end).map_err(|e| Error::io("read", &source, e))?;
        if library {
            copy_file(&end, &to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// One directory being copied whole.
struct Tree<'a> {
    root: &'a Path,
    /// The directories the copy is in the middle of, which a link may lead
    /// back to.
    within: Vec<PathBuf>,
}

impl Tree<'_> {
    /// Copy the contents of `from`, which is at `at` below the root.
    fn copy(&mut self, at: &Path, from: &Path, to: &Path) -> Result<(), Error> {
        files::create_dir_all(to)?;
        for entry in files::list(from)? {
            let name = entry.file_name();
            let (source, place) = (entry.path(), to.join(&name));
            let kind = entry
                .file_type()
                .map_err(|e| Error::io("inspect", &source, e))?;
            if kind.is_dir() {
                self.enter(&at.join(&name), &source, &place)?;
            } else if kind.is_symlink() {
                self.link(at, &name, &source, &place)?;
            } else if kind.is_file() {
                copy_file(&source, &place)?;
            }
        }
        Ok(())
    }

    fn enter(&mut self, at: &Path, from: &Path, to: &Path) -> Result<(), Error> {
        let real = resolve(from)?;
        if self.within.contains(&real) {
            return Ok(());
        }
        self.within.push(real);
        let copied = self.copy(at, from, to);
        self.within.pop();
        copied
    }

    /// A link that stays in the tree is made again, since what it leads to is
    /// copied too. One that leaves becomes a copy of what it leads to.
    fn link(&mut self, at: &Path, name: &OsStr, from: &Path, to: &Path) -> Result<(), Error> {
        let text = fs::read_link(from).map_err(|e| Error::io("read the link", from, e))?;
        if inside(at, &text) {
            return std::os::unix::fs::symlink(&text, to).map_err(|e| Error::io("create", to, e));
        }
        match fs::metadata(from) {
            Ok(meta) if meta.is_dir() && !self.root.starts_with(resolve(from)?) => {
                self.enter(&at.join(name), from, to)
            }
            Ok(meta) if meta.is_file() => copy_file(from, to),
            // It leads nowhere, or to no library.
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Error::io("inspect", from, error)),
        }
    }
}

/// Whether the link `text` in the directory `at` is relative and never climbs
/// out of the root.
fn inside(at: &Path, text: &Path) -> bool {
    let mut depth = at.components().count();
    for part in text.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => return false,
        }
    }
    true
}

/// A reflink where the filesystem has them, and a copy elsewhere.
fn copy_file(from: &Path, to: &Path) -> Result<(), Error> {
    fs::copy(from, to)
        .map(drop)
        .map_err(|e| Error::io("copy", from, e))
}

/// Whether the loader could map the file at `path`, which is found as `name`:
/// an ELF file of the shared type. A position independent program has that type
/// too, and names an interpreter. A library may do so as well, as libc does, so
/// then the name decides.
fn loadable(name: &OsStr, path: &Path) -> io::Result<bool> {
    let named = name.as_bytes().windows(3).any(|part| part == b".so");
    let elf = elf(path)?;
    Ok(elf.shared && (named || !elf.interpreter))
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
    match file.read_exact(&mut header) {
        // Too short for one.
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(Elf::default()),
        read => read?,
    }
    if !header.starts_with(b"\x7fELF\x02\x01") {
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
