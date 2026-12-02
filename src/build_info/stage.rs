//! Where the build stamp is made: a private stage directory brokkr allocates
//! inside Cargo's install `bin`, on the destination's filesystem by
//! construction. The only names brokkr adds to `bin` are that directory and,
//! at publication, the stamped file under the name Cargo gave it.
//!
//! The destination is bound once, before the first stamp: opened without
//! following a link, relative to one pinned `bin` descriptor, and required to
//! be a regular file with no set-ID or sticky bit. Its bytes are copied
//! through that descriptor into the stage, so `objcopy` reads the inode that
//! was checked, not whatever the name holds later. The stamped output is
//! read back, given the bound file's permission bits, synced, and renamed
//! over the destination only while the name still holds the bound inode; the
//! `bin` directory is synced after, best effort. What the stamped file
//! keeps is its permission bits. It is a new inode, as Cargo's own copy is:
//! owner, an access ACL or xattr set on Cargo's file by hand, file
//! capabilities and further hard links are not carried, and the POSIX ACL it
//! inherits is `bin`'s default, the same one Cargo's file inherited while
//! that default stays as it was. The bytes are assumed not to change through
//! an existing descriptor or link while the stamp is made; the inode check
//! only sees the name change. `objcopy` reaches the stage through the `bin`
//! path while publication uses the pinned descriptor, so a path that has
//! come to lead elsewhere by then fails the stamp. That check is not atomic
//! with the rename, and nothing ties the directory bound to the one Cargo
//! published into: that `ROOT/bin` keeps leading to one directory from
//! Cargo's copy through the rename is part of the precondition that nothing
//! else changes the install root while a brokkr command runs.
//!
//! Ownership is a positive record, as for brokkr's isolated Cargo caches: a
//! stage is a fresh `.brokkr-stamp-<token>` directory, the token 128 random
//! bits so no later run reuses a name an orphan still holds, mode `0700`, whose
//! first entry is an empty [`MARKER`] created exclusively, so its existence
//! is the whole record. Payload uses fixed names only. A stage is removed
//! payload first and marker last, so an interrupted removal keeps its proof.
//! [`sweep`] runs under the lock before the first `cargo install` into a
//! root, so a killed stamp's copies never stand between a retry and the disk
//! space Cargo needs. It retires a marked stage to a fresh
//! `.brokkr-stamp-retire-<token>` name without replacing anything before
//! clearing it, so an `objcopy` orphaned by a kill, which holds only
//! pathnames through the old name, cannot create an entry in a directory
//! that is being emptied; an empty stage, marked or not, is `rmdir`ed in one
//! step. Anything else under the namespace, an older brokkr's loose scratch
//! files included, has no record and is named and kept. The guarantee is
//! against interruption, not power loss.
//!
//! Not done, and why. Publishing by `RENAME_EXCHANGE` and checking the file
//! swapped out would show readers a wrong executable before any rollback,
//! and a kill could leave the original at a stage name a sweep deletes.
//! Staging under brokkr's own state needs a copy back into `bin` whenever
//! the two are on different filesystems, which puts scratch back there.
//! Building with Cargo and publishing the bins brokkr's own way would change
//! how install builds and where it installs, which brokkr#205 ruled out, and
//! bypass Cargo's tracking of what it installed. Comparing the stamped
//! file's ACL with Cargo's is not done; the stable-default assumption above
//! is the contract.

use crate::output::ConsoleSession;
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::elf_section::{SECTION, read_stamp_file};
use crate::error::DevError;

/// The namespace every stage and retired stage is named in.
const PREFIX: &str = ".brokkr-stamp-";
/// The retired form, `PREFIX` `retire-<pid>-<n>`.
const RETIRED: &str = "retire-";
/// The ownership record: an empty regular file.
const MARKER: &str = ".brokkr-stamp-stage-v1";
/// The only payload names a stage holds.
const INPUT: &str = "input";
const INFO: &str = "info";
const STAMPED: &str = "stamped";

/// Cargo's install `bin`, pinned for one install.
pub(crate) struct BinDir {
    path: PathBuf,
    fd: File,
}

/// A destination bound for stamping.
pub(crate) struct Bound {
    name: OsString,
    path: PathBuf,
    file: File,
    identity: (u64, u64),
    mode: u32,
}

impl BinDir {
    /// `Ok(None)` when there is no `bin` yet, as before a first install.
    pub(crate) fn open(path: &Path) -> Result<Option<Self>, DevError> {
        match open_dir(path) {
            Ok(fd) => Ok(Some(Self {
                path: path.to_path_buf(),
                fd,
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err("cannot open", path, &e)),
        }
    }

    /// Bind the destination `name`, refusing anything but a plain regular
    /// file. The error says why it cannot be stamped.
    pub(crate) fn bind(&self, name: &OsStr) -> Result<Bound, String> {
        let path = self.path.join(name);
        let shown = crate::output::path(&path);
        let file = open_at(
            &self.fd,
            name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => format!("{shown} is not a regular file"),
            _ => format!("{shown} is not there to stamp: {e}"),
        })?;
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot stat {shown}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{shown} is not a regular file"));
        }
        let mode = meta.mode() & 0o7777;
        if mode & 0o7000 != 0 {
            return Err(format!(
                "{shown} has a set-ID or sticky bit ({mode:o}), which a stamped copy would \
                 confer on another inode"
            ));
        }
        Ok(Bound {
            name: name.to_owned(),
            path,
            file,
            identity: (meta.dev(), meta.ino()),
            mode,
        })
    }

    /// Stamp the bound destination with `content` through a fresh stage.
    pub(crate) fn stamp(
        &self,
        console: &ConsoleSession,
        objcopy: &Path,
        bound: &mut Bound,
        content: &[u8],
    ) -> Result<(), DevError> {
        let stage = Stage::allocate(console, self)?;
        let shown = crate::output::path(&bound.path);
        let fail =
            |what: &str, e: &dyn std::fmt::Display| DevError::Build(format!("{what} {shown}: {e}"));
        let mut input = create_at(&stage.fd, OsStr::new(INPUT))
            .map_err(|e| fail("cannot stage a copy of", &e))?;
        bound
            .file
            .rewind()
            .and_then(|()| io::copy(&mut bound.file, &mut input))
            .map_err(|e| fail("cannot copy", &e))?;
        // A successful cargo install --path replaces the bin even on a rerun.
        // An existing section is unexpected input, not evidence of a no-op.
        if read_stamp_file(&mut input, &stage.path.join(INPUT))
            .map_err(DevError::Build)?
            .is_some()
        {
            return Err(DevError::Build(format!(
                "{shown} already carries {SECTION}; cargo installed a file brokkr did not expect"
            )));
        }
        drop(input);
        create_at(&stage.fd, OsStr::new(INFO))
            .and_then(|mut f| f.write_all(content))
            .map_err(|e| fail("cannot stage the stamp for", &e))?;
        let mut section = OsString::from(format!("{SECTION}="));
        section.push(stage.path.join(INFO).as_os_str());
        let out = crate::output::child::command_output(
            console,
            crate::process::spawn::ChildPolicy::plain_command(objcopy)
                .arg("--add-section")
                .arg(&section)
                .arg(stage.path.join(INPUT))
                .arg(stage.path.join(STAMPED)),
        )
        .map_err(|e| fail("cannot run objcopy to stamp", &e))?;
        if !out.status.success() {
            return Err(DevError::Build(format!(
                "objcopy could not stamp {shown}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let mut stamped = open_at(
            &stage.fd,
            OsStr::new(STAMPED),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0,
        )
        .map_err(|e| fail("cannot open the stamped copy of", &e))?;
        let read_back =
            read_stamp_file(&mut stamped, &stage.path.join(STAMPED)).map_err(DevError::Build)?;
        if read_back.as_deref() != Some(content) {
            return Err(DevError::Build(format!(
                "the stamped copy of {shown} does not read back its {SECTION}"
            )));
        }
        stamped
            .set_permissions(std::fs::Permissions::from_mode(bound.mode))
            .and_then(|()| stamped.sync_all())
            .map_err(|e| fail("cannot finish the stamped copy of", &e))?;
        // objcopy reached the stage through the path; publication goes
        // through the pinned directory, so they must still be one.
        let pinned = id(&self.fd).map_err(|e| fail("cannot stat the bin of", &e))?;
        match std::fs::metadata(&self.path) {
            Ok(meta) if (meta.dev(), meta.ino()) == pinned => {}
            Ok(_) => {
                return Err(DevError::Build(format!(
                    "{} now leads to another directory than the one brokkr stamped {shown} in",
                    crate::output::path(&self.path)
                )));
            }
            Err(e) => return Err(fail("cannot stat the bin of", &e)),
        }
        match stat_at(&self.fd, &bound.name) {
            Ok(id) if id == bound.identity => {}
            Ok(_) => {
                return Err(DevError::Build(format!(
                    "{shown} was replaced while brokkr stamped it"
                )));
            }
            Err(e) => return Err(fail("cannot stat", &e)),
        }
        crate::atomic_write::publish_prepared(
            &stage.fd,
            OsStr::new(STAMPED),
            &stamped,
            &self.fd,
            &bound.name,
        )
        .map_err(|e| fail("cannot publish the stamped copy of", &e))?;
        if let Err(e) = self.fd.sync_all()
            && !matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP))
        {
            console.warn(&format!(
                "{shown} was stamped, but syncing {} failed: {e}; whether the stamp survives \
                 a crash is unconfirmed",
                crate::output::path(&self.path)
            ));
        }
        Ok(())
    }
}

/// One stage, removed however the stamp ends.
struct Stage<'a> {
    console: ConsoleSession,
    bin: &'a BinDir,
    name: OsString,
    path: PathBuf,
    fd: File,
    /// Whether this allocation's marker exists; until then the stage is
    /// only ever removed empty.
    marked: bool,
}

impl<'a> Stage<'a> {
    fn allocate(console: &ConsoleSession, bin: &'a BinDir) -> Result<Self, DevError> {
        loop {
            let name = OsString::from(format!("{PREFIX}{}", unique().map_err(DevError::Io)?));
            match mkdir_at(&bin.fd, &name) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err("cannot create a stamp stage in", &bin.path, &e)),
            }
            let path = bin.path.join(&name);
            let fd = open_dir_at(&bin.fd, &name).map_err(|e| io_err("cannot open", &path, &e))?;
            let mut stage = Self {
                console: console.clone(),
                bin,
                name,
                path,
                fd,
                marked: false,
            };
            create_at(&stage.fd, OsStr::new(MARKER))
                .map_err(|e| io_err("cannot mark", &stage.path, &e))?;
            stage.marked = true;
            return Ok(stage);
        }
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        let console = &self.console;
        let removed = if self.marked {
            remove(&self.bin.fd, &self.name, &self.fd)
        } else {
            unlink_at(&self.bin.fd, &self.name, true)
        };
        if let Err(e) = removed {
            console.warn(&format!(
                "could not remove stamp stage {}: {e}; the next install into this root \
                 tries again",
                crate::output::path(&self.path)
            ));
        }
    }
}

/// Remove the marked stage `stage`, at `name` in `bin`: payload, then the
/// marker, then the directory. An unknown entry or a failed payload removal
/// stops it with the marker kept, so the next sweep still knows it.
fn remove(bin: &File, name: &OsStr, stage: &File) -> io::Result<()> {
    let known: [&OsStr; 4] = [INPUT, INFO, STAMPED, MARKER].map(OsStr::new);
    if let Some(other) = list(stage)?
        .into_iter()
        .find(|n| !known.contains(&n.as_os_str()))
    {
        return Err(io::Error::other(format!(
            "it holds {}, which a stage never does",
            other.to_string_lossy()
        )));
    }
    for payload in [INPUT, INFO, STAMPED] {
        unlink_at(stage, OsStr::new(payload), false)?;
    }
    unlink_at(stage, OsStr::new(MARKER), false)?;
    unlink_at(bin, name, true)
}

/// Remove killed stamps' stages from `bin`, under the lock. Failures and
/// kept entries are warned about; none stops the install.
pub(crate) fn sweep(console: &ConsoleSession, bin: &Path) {
    let dir = match BinDir::open(bin) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(e) => {
            console.warn(&format!("cannot sweep stamp stages: {e}"));
            return;
        }
    };
    let names = match list(&dir.fd) {
        Ok(names) => names,
        Err(e) => {
            console.warn(&format!(
                "cannot list {} to sweep stamp stages: {e}",
                crate::output::path(bin)
            ));
            return;
        }
    };
    for name in names {
        let Some(tail) = name.as_bytes().strip_prefix(PREFIX.as_bytes()) else {
            continue;
        };
        let shown = bin.join(&name);
        let outcome = if stage_tail(tail) {
            sweep_one(&dir, &name)
        } else {
            Err(io::Error::other("not a name brokkr allocates"))
        };
        if let Err(e) = outcome {
            console.warn(&format!(
                "kept {} in Cargo's bin: {e}",
                crate::output::path(&shown)
            ));
        }
    }
}

/// `<token>` or `retire-<token>`.
fn stage_tail(tail: &[u8]) -> bool {
    let tail = tail.strip_prefix(RETIRED.as_bytes()).unwrap_or(tail);
    std::str::from_utf8(tail).is_ok_and(|t| crate::lockfile::RunToken::parse(t).is_some())
}

fn sweep_one(bin: &BinDir, name: &OsStr) -> io::Result<()> {
    // Empty, marked or not: one rmdir checks and removes it.
    match unlink_at(&bin.fd, name, true) {
        Ok(()) => return Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTEMPTY | libc::EEXIST)) => {}
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTDIR)) => {
            return Err(io::Error::other("no ownership record"));
        }
        Err(e) => return Err(e),
    }
    let stage = open_dir_at(&bin.fd, name)?;
    if !marked(&stage)? {
        return Err(io::Error::other("no ownership record"));
    }
    let identity = id(&stage)?;
    let retired = if name.as_bytes()[PREFIX.len()..].starts_with(RETIRED.as_bytes()) {
        name.to_owned()
    } else {
        loop {
            let retired = OsString::from(format!("{PREFIX}{RETIRED}{}", unique()?));
            match rename_noreplace(&bin.fd, name, &retired) {
                Ok(()) => break retired,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    };
    let moved = open_dir_at(&bin.fd, &retired)?;
    if id(&moved)? != identity {
        if retired != name {
            rename_noreplace(&bin.fd, &retired, name).map_err(|e| {
                io::Error::other(format!(
                    "it was replaced while being swept and is left at {}: {e}",
                    crate::output::path(Path::new(&retired))
                ))
            })?;
        }
        return Err(io::Error::other("replaced while being swept"));
    }
    remove(&bin.fd, &retired, &moved).map_err(|e| {
        io::Error::other(format!(
            "{e}; it is left at {}",
            crate::output::path(Path::new(&retired))
        ))
    })
}

/// Whether the stage holds its marker: an empty regular file, not a link.
fn marked(stage: &File) -> io::Result<bool> {
    let name = cstr(OsStr::new(MARKER))?;
    // SAFETY: zeroed is a valid `stat`, which the call overwrites on success.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor, a NUL-terminated name and a live `stat`.
    let rc = unsafe {
        libc::fstatat(
            stage.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(e)
        };
    }
    Ok(st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size == 0)
}

/// A fresh 128-bit token, never a name an earlier run used: an `objcopy`
/// orphaned by a killed run must not find a later run's stage under the
/// name it was given.
fn unique() -> io::Result<String> {
    crate::lockfile::RunToken::try_mint().map(|t| t.as_str().to_owned())
}

fn list(dir: &File) -> io::Result<Vec<OsString>> {
    std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect()
}

fn io_err(what: &str, path: &Path, e: &io::Error) -> DevError {
    DevError::Io(io::Error::new(
        e.kind(),
        format!("{what} {}: {e}", crate::output::path(path)),
    ))
}

fn id(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "nul in path"))
}

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// `bin` as the install reaches it, through any links on the way.
fn open_dir(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

fn open_at(dir: &File, name: &OsStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<File> {
    let name = cstr(name)?;
    // SAFETY: an open descriptor, a NUL-terminated name and the mode the
    // variadic argument takes; the descriptor is then owned by the File.
    let fd = check(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode,
        )
    })?;
    // SAFETY: a fresh descriptor nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_dir_at(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        0,
    )
}

/// A new private file, created exclusively and never through a link.
fn create_at(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir,
        name,
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
        0o600,
    )
}

fn mkdir_at(dir: &File, name: &OsStr) -> io::Result<()> {
    let name = cstr(name)?;
    // SAFETY: an open descriptor and a NUL-terminated name.
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) }).map(drop)
}

/// The no-follow identity of `name` in `dir`.
fn stat_at(dir: &File, name: &OsStr) -> io::Result<(u64, u64)> {
    let name = cstr(name)?;
    // SAFETY: zeroed is a valid `stat`, which the call overwrites on success.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor, a NUL-terminated name and a live `stat`.
    check(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    #[allow(clippy::useless_conversion)]
    Ok((u64::from(st.st_dev), u64::from(st.st_ino)))
}

/// Remove `name` from `dir`; absent is fine for a file, not for a directory.
fn unlink_at(dir: &File, name: &OsStr, directory: bool) -> io::Result<()> {
    let c = cstr(name)?;
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: an open descriptor and a NUL-terminated name.
    match check(unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) }) {
        Err(e) if !directory && e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other.map(drop),
    }
}

fn rename_noreplace(dir: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let (from, to) = (cstr(from)?, cstr(to)?);
    // SAFETY: one open descriptor and two NUL-terminated names.
    check(unsafe {
        libc::renameat2(
            dir.as_raw_fd(),
            from.as_ptr(),
            dir.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    })
    .map(drop)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn bin(label: &str) -> PathBuf {
        let dir = crate::test_scratch::scratch("stamp_stage", label);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        dir.join("bin")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_bound_destination_must_be_a_plain_regular_file() {
        let bin = bin("bind");
        std::fs::write(bin.join("tool"), b"x").unwrap();
        std::fs::set_permissions(bin.join("tool"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(bin.join("tool"), bin.join("link")).unwrap();
        std::fs::write(bin.join("setuid"), b"x").unwrap();
        std::fs::set_permissions(bin.join("setuid"), std::fs::Permissions::from_mode(0o4755))
            .unwrap();
        let dir = BinDir::open(&bin).unwrap().unwrap();
        assert_eq!(dir.bind(OsStr::new("tool")).unwrap().mode, 0o755);
        assert!(dir.bind(OsStr::new("link")).is_err());
        assert!(dir.bind(OsStr::new("setuid")).is_err());
        assert!(dir.bind(OsStr::new("absent")).is_err());
    }

    #[test]
    fn a_failed_stamp_leaves_nothing_in_bin() {
        let console = &crate::output::ConsoleSession::new();
        let bin = bin("failed");
        std::fs::write(bin.join("tool"), b"not an elf").unwrap();
        let dir = BinDir::open(&bin).unwrap().unwrap();
        let mut bound = dir.bind(OsStr::new("tool")).unwrap();
        assert!(
            dir.stamp(
                console,
                Path::new("/nonexistent/objcopy"),
                &mut bound,
                b"sha x\n"
            )
            .is_err()
        );
        assert_eq!(names(&bin), ["tool"]);
        assert_eq!(std::fs::read(bin.join("tool")).unwrap(), b"not an elf");
    }

    #[test]
    fn a_sweep_removes_marked_and_empty_stages_and_keeps_the_rest() {
        let console = &crate::output::ConsoleSession::new();
        let bin = bin("sweep");
        let token = || unique().unwrap();
        let marked = bin.join(format!("{PREFIX}{}", token()));
        std::fs::create_dir(&marked).unwrap();
        std::fs::write(marked.join(MARKER), b"").unwrap();
        std::fs::write(marked.join(STAMPED), b"big").unwrap();
        let retired = bin.join(format!("{PREFIX}{RETIRED}{}", token()));
        std::fs::create_dir(&retired).unwrap();
        std::fs::write(retired.join(MARKER), b"").unwrap();
        std::fs::create_dir(bin.join(format!("{PREFIX}{}", token()))).unwrap();
        let unmarked_name = format!("{PREFIX}{}", token());
        let unmarked = bin.join(&unmarked_name);
        std::fs::create_dir(&unmarked).unwrap();
        std::fs::write(unmarked.join(INPUT), b"x").unwrap();
        let foreign = bin.join(format!("{PREFIX}{}", token()));
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join(MARKER), b"").unwrap();
        std::fs::write(foreign.join("other"), b"x").unwrap();
        std::fs::write(bin.join(".brokkr-stamp-5-tool"), b"legacy").unwrap();
        std::fs::write(bin.join("tool"), b"x").unwrap();
        sweep(console, &bin);
        let left = names(&bin);
        assert_eq!(left.len(), 4, "{left:?}");
        assert!(left.contains(&unmarked_name));
        assert!(left.contains(&".brokkr-stamp-5-tool".to_owned()));
        assert!(left.contains(&"tool".to_owned()));
        // The foreign entry kept its stage, under the retired name, marker and all.
        let kept = left
            .iter()
            .find(|n| n.starts_with(".brokkr-stamp-retire-"))
            .unwrap();
        assert!(bin.join(kept).join(MARKER).is_file());
    }
}
