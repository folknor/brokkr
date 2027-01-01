//! In-place convention repairs that an interruption cannot leave ambiguous.
//! The target lock serializes cooperating fixers across aliases and
//! checkouts, and a backup outside the checkout keeps both versions.
//!
//! The target is never truncated while it is half written. Brokkr appends a
//! marker past the end of both versions, writes the new bytes under it, and
//! then cuts the file to its final length, which removes the marker in one
//! step. So the marker, derived from the backup, proves a partial write is
//! brokkr's own. An edit that happens to be a prefix of either version has
//! no marker and is refused, never overwritten.

use std::io::Seek as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;

use super::*;
use crate::fs_sync::sync_all;

/// The backups' directory below an anchor that is durably reachable.
fn store() -> io::Result<(PathBuf, PathBuf)> {
    #[cfg(test)]
    {
        static STATE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let state = STATE.get_or_init(|| crate::test_scratch::SCRATCH.dir("scope", "repair_state"));
        Ok((state.clone(), state.join("repairs")))
    }
    #[cfg(not(test))]
    {
        crate::user_dirs::home()
            .zip(crate::user_dirs::repairs_dir())
            .ok_or_else(|| io::Error::other("repair needs HOME for recovery data"))
    }
}

/// Scripts can read files outside Git's inventory. Start at the saved
/// names instead, then let recovery check the current inode and contents.
pub(crate) fn check_script_inputs(root: &Path) -> Result<(), DevError> {
    script_inputs(root).map_err(|e| DevError::io_at("cannot verify script inputs", root, e))
}

fn script_inputs(root: &Path) -> io::Result<()> {
    let (_, dir) = store()?;
    let entries = match fs::read_dir(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    let root = root.canonicalize()?;
    for entry in entries {
        let backup = entry?.path();
        if backup.extension().is_some_and(|ext| ext == "stage") {
            continue;
        }
        let data = match fs_probe::read_regular(&backup, LeafSymlinks::Reject, u64::MAX) {
            // A concurrent repair can finish after read_dir.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?
                .ok_or_else(|| pending(&backup, &io::Error::other("expected a regular file")))?,
        };
        let (name, _, _) = parse(&data)
            .ok_or_else(|| pending(&backup, &io::Error::other("unreadable repair backup")))?;
        let path = Path::new(std::ffi::OsStr::from_bytes(name));
        if path.starts_with(&root)
            && let Some(stamp) = regular_stamp(path)?
            && let Some(why) = unfinished(path, stamp)?
        {
            return Err(io::Error::other(format!("{}: {why}", output::path(path))));
        }
    }
    Ok(())
}

fn journal(stamp: Stamp) -> io::Result<PathBuf> {
    let (_, dir) = store()?;
    // Creation survives writes, renames and hard links. A path or ctime
    // would lose the backup during exactly the recovery we need to support.
    let key = format!("{}-{}", stamp.dev, stamp.ino);
    let Some(created) = stamp.created else {
        return Ok(dir.join(key));
    };
    let epoch = std::time::UNIX_EPOCH;
    let suffix = match created.duration_since(epoch) {
        Ok(age) => age.as_nanos().to_string(),
        Err(before) => format!("minus-{}", before.duration().as_nanos()),
    };
    Ok(dir.join(format!("{key}-{suffix}")))
}

/// The backup of the file with this stamp, if it has one.
fn find_backup(stamp: Stamp) -> io::Result<Option<PathBuf>> {
    let dated = journal(stamp)?;
    if dated.try_exists()? {
        return Ok(Some(dated));
    }
    // Backups without creation evidence can still belong to an edited
    // alias. Keep the conservative refusal for those ambiguous files.
    if stamp.created.is_none() {
        return Ok(None);
    }
    let undated = journal(Stamp {
        created: None,
        ..stamp
    })?;
    Ok(undated.try_exists()?.then_some(undated))
}

/// Read `backup` and pass on what it says about the file now at `canonical`.
/// The contents decide, whatever name reached the inode: a hard link or a
/// rename still holds brokkr's write. The saved name explains a refusal, since
/// a freed inode number can also be reused.
fn with_backup<T>(
    backup: &Path,
    canonical: &Path,
    f: impl FnOnce(&Versions<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let data = fs::read(backup)?;
    let (name, original, intended) =
        parse(&data).ok_or_else(|| io::Error::other("the repair backup is not readable"))?;
    f(&Versions::new(name, original, intended)).map_err(|e| {
        if name == canonical.as_os_str().as_encoded_bytes() {
            e
        } else {
            let saved = Path::new(std::ffi::OsStr::from_bytes(name));
            io::Error::other(format!("{e} (saved for {})", output::path(saved)))
        }
    })
}

fn writer(path: &Path) -> io::Result<File> {
    let target = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    target.try_lock().map_err(io::Error::from)?;
    if opened_path(&target)? != path {
        return Err(input_changed());
    }
    Ok(target)
}

/// What a target holds, judged against its backup.
#[derive(Debug, PartialEq, Eq)]
enum State {
    /// Exactly the original or the intended bytes.
    Whole,
    /// Brokkr's own write or restore, cut short.
    Partial,
    /// Anything else: someone else wrote it.
    Foreign,
}

/// Both versions of one repair and the marker that identifies its writes.
struct Versions<'a> {
    original: &'a [u8],
    intended: &'a [u8],
    marker: Vec<u8>,
}

impl<'a> Versions<'a> {
    /// The leading NUL keeps the marker from continuing any text.
    fn new(name: &[u8], original: &'a [u8], intended: &'a [u8]) -> Self {
        let mut digest = xxhash_rust::xxh3::Xxh3::new();
        for part in [name, original, intended] {
            digest.update(&(part.len() as u64).to_le_bytes());
            digest.update(part);
        }
        Self {
            original,
            intended,
            marker: format!("\0brokkr repair {:032x}", digest.digest128()).into_bytes(),
        }
    }

    /// Where the marker starts: past both versions.
    fn end(&self) -> usize {
        self.original.len().max(self.intended.len())
    }

    /// The byte under the marker before any intended byte replaces it. A
    /// longer intended version leaves a zero gap after the original.
    fn base(&self, at: usize) -> u8 {
        self.original.get(at).copied().unwrap_or(0)
    }

    /// The whole file between the last body write and the final cut.
    fn marked(&self) -> Vec<u8> {
        let rest = self.original.get(self.intended.len()..).unwrap_or_default();
        [self.intended, rest, &self.marker].concat()
    }

    fn state(&self, current: &[u8]) -> State {
        if current == self.original || current == self.intended {
            return State::Whole;
        }
        let Some((body, tail)) = current.split_at_checked(self.end()) else {
            return State::Foreign;
        };
        let mut body = body.iter().enumerate();
        let ours = if tail == self.marker {
            // Pages can reach the disk in any order, so each byte is judged
            // alone instead of looking for one boundary.
            body.all(|(at, byte)| *byte == self.base(at) || self.intended.get(at) == Some(byte))
        } else {
            // The marker itself was cut short, before any body write.
            !tail.is_empty()
                && self.marker.starts_with(tail)
                && body.all(|(at, byte)| *byte == self.base(at))
        };
        if ours { State::Partial } else { State::Foreign }
    }
}

fn verify(reader: &File, expected: &[u8]) -> io::Result<Stamp> {
    let stamp = Stamp::from(&reader.metadata()?);
    if stamp.size != expected.len() as u64 {
        return Err(input_changed());
    }
    let mut buffer = [0; 16384];
    for (index, chunk) in expected.chunks(buffer.len()).enumerate() {
        let offset = (index * buffer.len()) as u64;
        reader.read_exact_at(&mut buffer[..chunk.len()], offset)?;
        if &buffer[..chunk.len()] != chunk {
            return Err(input_changed());
        }
    }
    if Stamp::from(&reader.metadata()?) != stamp {
        return Err(input_changed());
    }
    Ok(stamp)
}

fn save(path: &Path, name: &[u8], versions: &Versions<'_>) -> io::Result<()> {
    let (anchor, dir) = store()?;
    crate::atomic_write::create_dir_all_durable(&anchor, &dir)?;
    // Only a locked target's owner can reuse its unpublished staging file.
    let stage = path.with_extension("stage");
    if stage.try_exists()? {
        fs::remove_file(&stage)?;
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stage)?;
    file.write_all(&(versions.original.len() as u64).to_le_bytes())?;
    file.write_all(&(name.len() as u64).to_le_bytes())?;
    file.write_all(name)?;
    file.write_all(versions.original)?;
    file.write_all(versions.intended)?;
    sync_all(&file)?;
    fs::hard_link(&stage, path)?;
    fs::remove_file(stage)?;
    sync_all(&File::open(dir)?)
}

/// Drop a backup the target no longer needs. An unlink a crash undid would
/// judge later edits against versions they have nothing to do with.
fn discard(backup: &Path) -> io::Result<()> {
    fs::remove_file(backup)?;
    let (_, dir) = store()?;
    sync_all(&File::open(dir)?)
}

/// What `reader` holds, with its bytes. Recovery and the config reader both ask
/// here, so they cannot disagree about whose write it is.
fn judge(reader: &File, versions: &Versions<'_>) -> io::Result<(State, Vec<u8>)> {
    let stamp = Stamp::from(&reader.metadata()?);
    let limit = versions.end() + versions.marker.len();
    let Some(len) = usize::try_from(stamp.size).ok().filter(|len| *len <= limit) else {
        return Ok((State::Foreign, Vec::new()));
    };
    let mut current = vec![0; len];
    reader.read_exact_at(&mut current, 0)?;
    if Stamp::from(&reader.metadata()?) != stamp {
        return Err(input_changed());
    }
    Ok((versions.state(&current), current))
}

/// Return a partial write to the original. A whole version stays, since a
/// completed repair can outlive the process that owed its backup's removal.
/// The marker goes last here too, so an interrupted restore can be retried.
fn restore(reader: &File, target: &File, versions: &Versions<'_>) -> io::Result<()> {
    match judge(reader, versions)?.0 {
        State::Whole => {}
        State::Partial => {
            target.write_all_at(versions.original, 0)?;
            sync_all(target)?;
            target.set_len(versions.original.len() as u64)?;
            verify(reader, versions.original)?;
        }
        State::Foreign => return Err(foreign()),
    }
    sync_all(target)
}

fn foreign() -> io::Error {
    io::Error::other("the contents are neither saved version nor brokkr's own partial write")
}

fn pending(path: &Path, error: &io::Error) -> io::Error {
    io::Error::other(format!("{error}. Repair backup at {}", output::path(path)))
}

/// Finish or undo an interrupted repair of the file `path` names now. `Ok`
/// also when there is nothing to recover. An error names the backup.
pub(crate) fn recover(path: &Path) -> io::Result<()> {
    let Some(stamp) = regular_stamp(path)? else {
        return Ok(());
    };
    let Some(backup) = find_backup(stamp)? else {
        return Ok(());
    };
    let resume = || {
        let canonical = path.canonicalize()?;
        let target = writer(&canonical)?;
        let reader = File::open(&canonical)?;
        if Stamp::from(&target.metadata()?) != stamp || Stamp::from(&reader.metadata()?) != stamp {
            return Err(input_changed());
        }
        with_backup(&backup, &canonical, |versions| {
            restore(&reader, &target, versions)
        })?;
        discard(&backup)
    };
    resume().map_err(|e| pending(&backup, &e))
}

/// Whether [`recover`] would find a backup for the file `path` names now.
/// Reads only: a run without the lock asks this to learn that the bytes on
/// disk may not be the project's.
pub(super) fn owes_recovery(path: &Path) -> io::Result<bool> {
    let Some(stamp) = regular_stamp(path)? else {
        return Ok(false);
    };
    Ok(find_backup(stamp)?.is_some())
}

fn regular_stamp(path: &Path) -> io::Result<Option<Stamp>> {
    let stamp = match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Stamp::from(&meta),
        Ok(_) => return Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    Ok(Some(stamp))
}

/// Why the regular file at `path`, observed under `stamp`, holds neither
/// version of a repair that has a backup. `None` for a file without a backup
/// and for a whole version, whose bytes are the project's although the
/// backup's removal is still owed. Reads only.
pub(super) fn unfinished(path: &Path, stamp: Stamp) -> io::Result<Option<io::Error>> {
    let Some(backup) = find_backup(stamp)? else {
        return Ok(None);
    };
    let reader = File::open(path)?;
    if Stamp::from(&reader.metadata()?) != stamp {
        return Err(input_changed());
    }
    let judged = with_backup(&backup, path, |versions| {
        match judge(&reader, versions)?.0 {
            State::Whole => Ok(()),
            State::Partial => Err(io::Error::other(
                "a gremlin repair was cut short, which the next brokkr check that repairs \
                 this file undoes",
            )),
            State::Foreign => Err(foreign()),
        }
    });
    Ok(judged.err().map(|e| pending(&backup, &e)))
}

/// How often [`read_text`] starts over on a file that moves beneath it. No
/// count is enough for every schedule of a live writer. A file at rest,
/// interrupted repair or not, never needs a second read.
const READ_ATTEMPTS: usize = 5;

/// A TOML input's text as its author last left it.
pub(crate) struct RepairableText {
    pub(crate) text: String,
    /// Set when `text` is a repair's saved original and not what is on disk.
    pub(crate) unfinished: Option<Unfinished>,
}

/// A repair that was cut short, or that another process is making now. From
/// outside the target's lock the two look alike.
pub(crate) struct Unfinished {
    pub(crate) on_disk: Vec<u8>,
    pub(crate) backup: PathBuf,
}

/// Read a TOML input that a repair may have left half written, and write
/// nothing. The saved original stands in for a file that [`recover`] would
/// restore to it. Taking no lock on the target is deliberate: a repair gives
/// up when it finds one, so a reader could fail a healthy check.
///
/// Anything but a regular file is read once, to its end.
pub(crate) fn read_text(file: &File) -> io::Result<RepairableText> {
    read_text_with(file, |file| fs_probe::read_toml_text(file))
}

fn read_text_with(
    mut file: &File,
    mut read: impl FnMut(&File) -> io::Result<String>,
) -> io::Result<RepairableText> {
    if !file.metadata()?.is_file() {
        return fs_probe::read_toml_text(file).map(|text| RepairableText {
            text,
            unfinished: None,
        });
    }
    for attempt in 0..READ_ATTEMPTS {
        // Not before the first read, which a file that can't seek still allows.
        if attempt > 0 {
            file.rewind()?;
        }
        let stamp = Stamp::from(&file.metadata()?);
        let result = match read(file) {
            Ok(text) => Ok(RepairableText {
                text,
                unfinished: None,
            }),
            // A torn character can stop the read long before the marker.
            Err(refusal) if refusal.kind() == io::ErrorKind::InvalidData => {
                read_original(file, stamp, refusal)
            }
            Err(error) => Err(error),
        };
        // A repair can start or finish between two reads, and what they
        // returned is then neither version. That also voids an error.
        if Stamp::from(&file.metadata()?) == stamp {
            return result;
        }
    }
    Err(io::Error::other("the file kept changing while it was read"))
}

/// The saved original for a file whose text was refused, or that refusal.
fn read_original(file: &File, stamp: Stamp, refusal: io::Error) -> io::Result<RepairableText> {
    let explained = |e: &io::Error| io::Error::other(format!("{refusal}. {e}"));
    let backup = match find_backup(stamp) {
        Ok(Some(backup)) => backup,
        Ok(None) => return Err(refusal),
        Err(e) => return Err(explained(&e)),
    };
    let judged = opened_path(file).and_then(|canonical| {
        with_backup(&backup, &canonical, |versions| {
            match judge(file, versions)? {
                (State::Partial, on_disk) => Ok(Some((versions.original.to_vec(), on_disk))),
                (State::Whole, _) => Ok(None),
                (State::Foreign, _) => Err(foreign()),
            }
        })
    });
    match judged {
        Ok(Some((original, on_disk))) => Ok(RepairableText {
            // The fixer also takes text that no TOML document may hold.
            text: fs_probe::read_toml_text(&original[..])?,
            unfinished: Some(Unfinished { on_disk, backup }),
        }),
        Ok(None) => Err(refusal),
        Err(e) => Err(explained(&pending(&backup, &e))),
    }
}

/// Leave the file at `path` as a process that died with `written` bytes of
/// `intended` in place would, and name the backup.
#[cfg(test)]
pub(crate) fn leave_unfinished(path: &Path, intended: &[u8], written: usize) -> PathBuf {
    let stage = || -> io::Result<PathBuf> {
        let original = fs::read(path)?;
        let canonical = path.canonicalize()?;
        let name = canonical.as_os_str().as_encoded_bytes();
        let versions = Versions::new(name, &original, intended);
        let backup = journal(Stamp::from(&fs::metadata(path)?))?;
        save(&backup, name, &versions)?;
        let mut torn = original.clone();
        torn.resize(versions.end(), 0);
        torn[..written].copy_from_slice(&intended[..written]);
        torn.extend_from_slice(&versions.marker);
        fs::write(path, torn)?;
        Ok(backup)
    };
    stage().unwrap_or_else(|error| panic!("cannot stage an unfinished repair: {error}"))
}

/// The saved name, original and intended bytes, as [`save`] wrote them.
fn parse(data: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let (original, data) = data.split_first_chunk::<8>()?;
    let (name, data) = data.split_first_chunk::<8>()?;
    let len = |raw: &[u8; 8]| usize::try_from(u64::from_le_bytes(*raw)).ok();
    let (name, data) = data.split_at_checked(len(name)?)?;
    let (original, intended) = data.split_at_checked(len(original)?)?;
    Some((name, original, intended))
}

impl TreeSnapshot {
    pub(super) fn repair(
        &self,
        rel: &Path,
        source: &EditSource,
        bytes: &[u8],
        write: impl FnOnce(&mut File, &[u8]) -> io::Result<()>,
    ) -> io::Result<Stamp> {
        let observed = &source.observed;
        let mut target = writer(&observed.canonical)?;
        let check_name = |expected: Stamp| {
            if matches!(self.inspect(rel), Ok(Some((name, meta)))
                if name == observed.canonical && Stamp::from(&meta) == expected)
            {
                Ok(())
            } else {
                Err(input_changed())
            }
        };
        observed.check(&target)?;
        check_name(source.stamp)?;
        let backup = journal(source.stamp)?;
        let name = observed.canonical.as_os_str().as_encoded_bytes();
        let versions = Versions::new(name, &source.bytes, bytes);
        save(&backup, name, &versions).map_err(|e| {
            io::Error::other(format!(
                "cannot save repair backup at {}: {e}",
                output::path(&backup)
            ))
        })?;
        let mut started = false;
        let mut complete = false;
        let apply = || {
            check_name(source.stamp)?;
            observed.check(&source.file)?;
            if let Some(previous) = observed.file.borrow_mut().bytes.take() {
                self.cached_bytes
                    .set(self.cached_bytes.get() - previous.len());
            }
            started = true;
            target.write_all_at(&versions.marker, versions.end() as u64)?;
            // The marker must be on disk before anything it accounts for.
            sync_all(&target)?;
            write(&mut target, bytes)?;
            sync_all(&target)?;
            // Another writer's bytes must not be cut to this length.
            verify(&source.file, &versions.marked())?;
            target.set_len(bytes.len() as u64)?;
            complete = true;
            sync_all(&target)?;
            let stamp = verify(&source.file, bytes)?;
            check_name(stamp)?;
            Ok(stamp)
        };
        match apply() {
            Ok(stamp) => {
                discard(&backup).map_err(|e| pending(&backup, &e))?;
                Ok(stamp)
            }
            Err(error) if !started => {
                discard(&backup).map_err(|e| pending(&backup, &e))?;
                Err(error)
            }
            Err(error) if complete => Err(pending(&backup, &error)),
            Err(error) => {
                if let Err(failure) =
                    restore(&source.file, &target, &versions).and_then(|()| discard(&backup))
                {
                    return Err(pending(
                        &backup,
                        &io::Error::other(format!("{error}. Recovery failed: {failure}")),
                    ));
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn partial_write_rolls_back_and_restart_recovers_an_alias() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "scope", "repair_restart");
        let outside = crate::test_scratch::SCRATCH.dir("scope", "repair_external");
        let path = outside.join("target");
        let alias = outside.join("alias");
        let rel = Path::new("guide.md");
        fs::write(&path, b"original").unwrap();
        fs::hard_link(&path, &alias).unwrap();
        // The restarted run reaches the inode by a name the backup lacks.
        std::os::unix::fs::symlink(&alias, root.join(rel)).unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(rel).unwrap().unwrap();
        let backup = journal(source.stamp).unwrap();
        let result = tree.write_with(rel, source, b"fixed".to_vec(), |file, bytes| {
            file.write_all(&bytes[..2])?;
            Err(io::Error::other("short write"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(!backup.exists());

        // Leave the state a process exit during the body write would leave.
        let canonical = path.canonicalize().unwrap();
        let name = canonical.as_os_str().as_encoded_bytes();
        let versions = Versions::new(name, b"original", b"fixed");
        save(&backup, name, &versions).unwrap();
        fs::write(&path, [b"fixginal".as_slice(), &versions.marker].concat()).unwrap();
        let restarted = TreeSnapshot::load(console, &root).unwrap();
        let recovered = restarted.read_for_edit(rel).unwrap().unwrap();
        assert_eq!(&*recovered.bytes, b"original");
        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(!backup.exists());
    }

    /// Every file an interrupted repair or restore can leave is recognized,
    /// and no unmarked prefix of either version is.
    #[test]
    fn only_marked_contents_are_brokkrs_own_partial_write() {
        for (original, intended) in [
            (b"before it".as_slice(), b"after".as_slice()),
            (b"short", b"rather longer"),
            (b"equal", b"other"),
        ] {
            let versions = Versions::new(b"/name", original, intended);
            let end = versions.end();
            let mut base = original.to_vec();
            base.resize(end, 0);
            for cut in 1..=versions.marker.len() {
                let torn = [base.as_slice(), &versions.marker[..cut]].concat();
                assert_eq!(versions.state(&torn), State::Partial);
            }
            for cut in 0..=intended.len() {
                let body = [&intended[..cut], &base[cut..]].concat();
                let marked = [body.as_slice(), &versions.marker].concat();
                assert_eq!(versions.state(&marked), State::Partial);
            }
            let marked = versions.marked();
            assert_eq!(versions.state(&marked), State::Partial);
            for version in [original, intended] {
                assert_eq!(versions.state(version), State::Whole);
                for cut in 0..version.len() {
                    assert_eq!(versions.state(&version[..cut]), State::Foreign);
                }
            }
            let mut edited = marked;
            edited[0] = b'#';
            assert_eq!(versions.state(&edited), State::Foreign);
        }
    }

    #[test]
    fn a_reader_gets_the_saved_original_and_writes_nothing() {
        let root = crate::test_scratch::SCRATCH.dir("scope", "repair_read");
        let path = root.join("config");
        // The cut leaves half a character, far ahead of the marker.
        let original = format!("# \u{2014}\n{}a = 1\n", "# filler\n".repeat(20_000));
        let intended = original.replace('\u{2014}', "-");
        for written in [0, 3, intended.len()] {
            fs::write(&path, &original).unwrap();
            let backup = leave_unfinished(&path, intended.as_bytes(), written);
            let (torn, saved) = (fs::read(&path).unwrap(), fs::read(&backup).unwrap());
            let read = read_text(&File::open(&path).unwrap()).unwrap();
            assert_eq!(read.text, original);
            let unfinished = read.unfinished.unwrap();
            assert_eq!(unfinished.backup, backup);
            assert_eq!(unfinished.on_disk, torn);
            assert_eq!(fs::read(&path).unwrap(), torn);
            assert_eq!(fs::read(&backup).unwrap(), saved);
            recover(&path).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn scripts_only_refuse_torn_inputs_in_their_checkout() {
        let root = crate::test_scratch::SCRATCH.dir("scope", "script_inputs");
        let path = root.join("input.md");
        fs::write(&path, "original").unwrap();
        let backup = leave_unfinished(&path, b"fixed", 1);
        let error = script_inputs(&root).unwrap_err().to_string();
        assert!(
            error.contains("input.md") && error.contains("cut short"),
            "{error}"
        );
        script_inputs(&crate::test_scratch::SCRATCH.dir("scope", "other_checkout")).unwrap();
        fs::write(&path, "fixed").unwrap();
        script_inputs(&root).unwrap();
        discard(&backup).unwrap();
    }

    #[test]
    fn a_reader_refuses_what_recovery_would_not_restore() {
        let root = crate::test_scratch::SCRATCH.dir("scope", "repair_read_foreign");
        let path = root.join("config");
        let read = || read_text(&File::open(&path).unwrap()).map(|read| read.text);
        fs::write(&path, b"a = 1 # \0").unwrap();
        let plain = read().unwrap_err().to_string();
        assert!(plain.contains("NUL byte"), "{plain}");
        assert!(!plain.contains("backup"), "{plain}");

        // A whole version that no TOML document may hold stays refused.
        let backup = leave_unfinished(&path, b"a = 2 # \0", 0);
        fs::write(&path, b"a = 2 # \0").unwrap();
        assert_eq!(read().unwrap_err().to_string(), plain);

        fs::write(&path, b"someone else's \0 edit").unwrap();
        let error = read().unwrap_err().to_string();
        assert!(error.contains("NUL byte"), "{error}");
        assert!(
            error.contains(&output::path(&backup).to_string()),
            "{error}"
        );
        discard(&backup).unwrap();
    }

    /// Both halves of such a read are valid, and together they are a file
    /// that never existed.
    #[test]
    fn a_read_that_spans_a_repair_starts_over() {
        let root = crate::test_scratch::SCRATCH.dir("scope", "repair_read_race");
        let path = root.join("config");
        let (before, after) = ("a = 'one'\nb = 'one'\n", "a = 'two'\nb = 'two'\n");
        fs::write(&path, before).unwrap();
        let file = File::open(&path).unwrap();
        let mut reads = 0;
        let read = read_text_with(&file, |mut file| {
            reads += 1;
            let mut text = String::new();
            file.take(10).read_to_string(&mut text)?;
            if reads == 1 {
                // Another size too, so that a coarse clock can't hide it.
                fs::write(&path, format!("{after}# longer\n"))?;
            }
            file.read_to_string(&mut text)?;
            Ok(text)
        })
        .unwrap();
        assert_eq!(read.text, format!("{after}# longer\n"));
        assert_eq!(reads, 2);

        let restless = read_text_with(&file, |_| {
            OpenOptions::new()
                .append(true)
                .open(&path)?
                .write_all(b"#")?;
            Ok(String::new())
        });
        let Err(error) = restless else {
            panic!("a file that never held still was accepted");
        };
        assert!(error.to_string().contains("kept changing"), "{error}");
    }

    #[test]
    fn reused_inode_leaves_the_previous_files_backup_alone() {
        let root = crate::test_scratch::SCRATCH.dir("scope", "repair_reuse");
        let path = root.join("other");
        fs::write(&path, b"unrelated").unwrap();
        let stamp = Stamp::from(&fs::metadata(&path).unwrap());
        // Model reuse deterministically, even on a filesystem without btime.
        let previous = Stamp {
            created: Some(if stamp.created == Some(std::time::UNIX_EPOCH) {
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)
            } else {
                std::time::UNIX_EPOCH
            }),
            ..stamp
        };
        let stale = journal(previous).unwrap();
        let name = b"/old";
        save(&stale, name, &Versions::new(name, b"before", b"after")).unwrap();
        recover(&path).unwrap();
        assert!(stale.exists());
        assert_eq!(fs::read(&path).unwrap(), b"unrelated");
        discard(&stale).unwrap();

        let legacy = journal(Stamp {
            created: None,
            ..stamp
        })
        .unwrap();
        save(&legacy, name, &Versions::new(name, b"before", b"after")).unwrap();
        assert!(
            recover(&path)
                .unwrap_err()
                .to_string()
                .contains("saved for")
        );
        discard(&legacy).unwrap();
    }

    #[test]
    fn an_independent_prefix_edit_is_kept_and_names_the_backup() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "scope", "repair_prefix");
        let rel = Path::new("guide.md");
        let path = root.join(rel);
        fs::write(&path, b"original").unwrap();
        let backup = journal(Stamp::from(&fs::metadata(&path).unwrap())).unwrap();
        let canonical = path.canonicalize().unwrap();
        let name = canonical.as_os_str().as_encoded_bytes();
        save(&backup, name, &Versions::new(name, b"original", b"fixed")).unwrap();
        for edit in [b"orig".as_slice(), b"fix", b""] {
            fs::write(&path, edit).unwrap();
            let error = recover(&path).unwrap_err().to_string();
            assert!(error.contains("Repair backup at"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), edit);
            assert!(backup.exists());
        }
        // A completed repair only owes the backup's removal.
        fs::write(&path, b"fixed").unwrap();
        recover(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fixed");
        assert!(!backup.exists());
    }

    #[test]
    fn equal_length_concurrent_edit_cannot_supply_the_cached_stamp() {
        let console = &ConsoleSession::new();
        let root = crate::scope::test_git_tree(console, "scope", "repair_race");
        let rel = Path::new("guide.md");
        let path = root.join(rel);
        fs::write(&path, b"original").unwrap();
        let tree = TreeSnapshot::load(console, &root).unwrap();
        let source = tree.read_for_edit(rel).unwrap().unwrap();
        let backup = journal(source.stamp).unwrap();
        let result = tree.write_with(rel, source, b"fixed".to_vec(), |file, bytes| {
            file.write_all(bytes)?;
            fs::write(&path, b"other")
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert!(tree.read_file(rel).is_err());
        assert!(tree.verify_prose(console).is_err());
        assert!(recover(&path).is_err());
        fs::remove_file(backup).unwrap();
    }

    /// The config's repair failing, or cut short by a death, under a filtered
    /// copy that was already replaced for it.
    #[test]
    fn an_unfinished_repair_of_a_stripped_config_restores() {
        use crate::cargo_config_strip::StripSpec;

        let console = &ConsoleSession::new();
        let (project, build) = crate::project::detect_roots().unwrap();
        let lock = crate::lockfile::test_hold(console, &project, &build);
        let policy = crate::tree_policy::TreePolicy {
            strip_rustflags: vec![
                StripSpec::parse(&toml::Value::String("-Copt-level=2".into())).unwrap(),
            ],
            ..Default::default()
        };
        let before = "# one\n[build]\nrustflags = ['-Copt-level=2']\n";
        let after = before.replace("one", "three");
        let rel = Path::new(".cargo/config.toml");
        for ending in ["failed", "died", "died_unlocked"] {
            let name = format!("strip_repair_{ending}");
            let root = crate::scope::test_git_tree(console, "scope", &name);
            fs::create_dir(root.join(".cargo")).unwrap();
            fs::write(root.join(rel), before).unwrap();
            let edit = lock.edit_tree(console, &root, &policy).unwrap();
            let tree = TreeSnapshot::load(console, &root).unwrap();
            let source = tree.read_for_edit(rel).unwrap().unwrap();
            let backup = journal(source.stamp).unwrap();
            let stored = source.observed.canonical.clone();
            let result = tree.write_with(rel, source, after.clone().into_bytes(), |file, bytes| {
                file.write_all(&bytes[..4])?;
                Err(io::Error::other("short write"))
            });
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&stored).unwrap(), before);
            let live = fs::read_to_string(root.join(rel)).unwrap();
            assert!(live.contains("three"), "{live}");
            if ending != "failed" {
                let name = stored.as_os_str().as_encoded_bytes();
                let versions = Versions::new(name, before.as_bytes(), after.as_bytes());
                save(&backup, name, &versions).unwrap();
                let mut torn = before.as_bytes().to_vec();
                torn.resize(versions.end(), 0);
                torn[..4].copy_from_slice(&after.as_bytes()[..4]);
                fs::write(&stored, [torn.as_slice(), &versions.marker].concat()).unwrap();
            }
            if ending == "died_unlocked" {
                // What a later process does, knowing no policy.
                crate::cargo_config_strip::transaction::recover(&root).unwrap();
                assert_eq!(fs::read_to_string(root.join(rel)).unwrap(), before);
            }
            drop(edit);
            assert_eq!(fs::read_to_string(root.join(rel)).unwrap(), before);
            assert_eq!(fs::read_dir(root.join(".cargo")).unwrap().count(), 1);
            assert!(!backup.exists());
            drop(lock.edit_tree(console, &root, &policy).unwrap());
        }

        // With nothing stripped the torn file is the live one. Activation has
        // to read it, so it mends it first.
        let plain = "# one\n[build]\n";
        let root = crate::scope::test_git_tree(console, "scope", "strip_repair_live");
        let path = root.join(rel);
        fs::create_dir(root.join(".cargo")).unwrap();
        fs::write(&path, plain).unwrap();
        let backup = journal(Stamp::from(&fs::metadata(&path).unwrap())).unwrap();
        let versions = Versions::new(b"/name", plain.as_bytes(), b"# two\n[build]\n");
        save(&backup, b"/name", &versions).unwrap();
        fs::write(&path, [plain.as_bytes(), &versions.marker].concat()).unwrap();
        drop(lock.edit_tree(console, &root, &policy).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), plain);
        assert!(!backup.exists());

        // A config brokkr refuses to edit is not mended through its link.
        let target = root.join("target.toml");
        fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        save(&backup, b"/name", &versions).unwrap();
        let torn = [plain.as_bytes(), &versions.marker].concat();
        fs::write(&target, &torn).unwrap();
        assert!(lock.edit_tree(console, &root, &policy).is_err());
        assert_eq!(fs::read(&target).unwrap(), torn);
        assert!(backup.exists());
        discard(&backup).unwrap();
    }
}
