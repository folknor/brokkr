//! One run for identical commands that wait for the lock together.
//!
//! A command that can share puts a key in its queue record: a hash of
//! everything its result may depend on that was settled before the wait. The
//! one that takes the lock enlists the waiters with its key before it reads
//! anything of the tree. Whoever queues later is not enlisted, so nobody gets a
//! verdict on a tree older than its own arrival. The key excludes the
//! executable so a waiter can restart after enlistment. Only the same
//! executable can accept the resulting transcript.
//!
//! The runner's console output goes into a transcript, linked beside each
//! enlisted waiter's record as `TOKEN.out`. A regular file, since a reader
//! that stops must not be able to block a command that holds the lock. The
//! transcript ends with the verdict, written while the runner still holds the
//! global flock. So once that flock is free every run is decided: a transcript
//! has its end, or its run gave no verdict.
//!
//! An enlisted waiter stays an ordinary waiter with its record, heartbeat and
//! place. It takes a result by claiming its record, as it would claim the
//! lock, so a cancel and a delivery cannot both win. If the runner gives no
//! verdict, the next in line runs and enlists the rest.
//!
//! What a sandbox changes cannot be known from inside or outside it, so it is
//! no part of the key, and commands in separate sandboxes share. A pass counts
//! for everyone. Any other verdict of a sandboxed run counts only where the
//! confinement looks the same, and elsewhere the waiter runs for itself.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use brokkr_lock::RunToken;

use super::queue::{self, Standing};
use super::schema::{Fields, escape_value};
use crate::error::{DevError, EXIT_INTERRUPTED, EXIT_SUCCESS, ProcessVerdict};
use crate::output::{ConsoleSession, Stream};
use crate::pending_lock::{LockAccess, PENDING_EXT, open_lock, try_exclusive, try_shared};
use crate::preflight::digest::Sha256State;

/// An enlisted waiter's link to its runner's transcript.
pub(super) const OUT_EXT: &str = "out";

const SHARE_KEY: &str = "share";
const CONFINEMENT_KEY: &str = "confinement";

/// A longer transcript is given up, and each waiter runs for itself.
const MAX_TRANSCRIPT_BYTES: u64 = crate::run_log::LIVE_RUN_LOG_BYTES as u64;

const HEADER: u8 = 1;
const STDOUT: u8 = 2;
const STDERR: u8 = 3;
const END: u8 = 4;
/// A frame is its kind, the payload's length and the payload.
const FRAME_HEAD: usize = 5;
const END_MAGIC: &[u8; 8] = b"BRKSHEND";
/// The exit code, the magic and the length of the whole transcript.
const END_PAYLOAD: usize = 4 + 8 + 8;
const END_FRAME: usize = FRAME_HEAD + END_PAYLOAD;
/// [`END_PAYLOAD`] as the frame head spells it.
const END_LENGTH: [u8; 4] = [20, 0, 0, 0];
const _: () = assert!(END_PAYLOAD == END_LENGTH[0] as usize);

/// Variables that name the caller's harness, session, terminal or desktop.
/// Their settings are taken to be interchangeable: two agents are otherwise
/// never alike. Everything else is part of the key by name and value, since a
/// build script or a test can read any of it.
const CALLER_PREFIXES: [&str; 9] = [
    "CODEX_",
    "CLAUDE",
    "HRAFNAR_",
    "SHEPR_",
    "KITTY_",
    "TMUX",
    "WEZTERM_",
    "MCFLY_",
    "XDG_SESSION",
];
const CALLER_NAMES: [&str; 17] = [
    "AI_AGENT",
    "_",
    "SHLVL",
    "OLDPWD",
    "TERM_SESSION_ID",
    "WINDOWID",
    "COLUMNS",
    "LINES",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
    "SYSTEMD_EXEC_PID",
    "DESKTOP_STARTUP_ID",
    "XDG_ACTIVATION_TOKEN",
    "GIO_LAUNCHED_DESKTOP_FILE",
    "GIO_LAUNCHED_DESKTOP_FILE_PID",
    "SSH_CLIENT",
    "SSH_CONNECTION",
];
/// The harness variables that say how it confines a command.
const CONFINEMENT_ENV_PREFIX: &str = "CODEX_SANDBOX";

fn names_the_caller(name: &[u8]) -> bool {
    CALLER_NAMES.iter().any(|known| known.as_bytes() == name)
        || CALLER_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix.as_bytes()))
}

/// What a waiter's record says about sharing. Hashes only: the environment has
/// secrets in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    key: String,
    confinement: String,
}

impl Share {
    pub(super) fn write(&self, out: &mut impl io::Write) -> io::Result<()> {
        writeln!(out, "{SHARE_KEY}={}", escape_value(&self.key))?;
        writeln!(out, "{CONFINEMENT_KEY}={}", escape_value(&self.confinement))
    }

    pub(super) fn read(fields: &Fields<'_>) -> Option<Self> {
        Some(Self {
            key: fields.text(SHARE_KEY)?,
            confinement: fields.text(CONFINEMENT_KEY)?,
        })
    }

    #[cfg(test)]
    pub(super) fn for_tests(key: &str, confinement: &str) -> Self {
        Self {
            key: key.into(),
            confinement: confinement.into(),
        }
    }
}

/// Hashes length-framed parts, so no two lists of parts are alike.
struct Parts(Sha256State);

impl Parts {
    fn new() -> Self {
        Self(Sha256State::new())
    }

    fn add(&mut self, part: &[u8]) {
        self.0.update(&(part.len() as u64).to_le_bytes());
        self.0.update(part);
    }

    fn add_file_identity(&mut self, path: &Path) -> io::Result<()> {
        let meta = fs::metadata(path)?;
        self.add(path.as_os_str().as_bytes());
        self.add(&meta.dev().to_le_bytes());
        self.add(&meta.ino().to_le_bytes());
        Ok(())
    }

    fn finish(self) -> String {
        self.0.finish().to_string()
    }
}

/// This command's side of sharing, from before its wait to its verdict.
pub(crate) struct SharedRun {
    share: Share,
    /// This process is in no sandbox.
    plain: bool,
}

impl SharedRun {
    /// `None` where something the key needs can't be read: the command then
    /// runs for itself.
    pub(crate) fn capture(
        console: &ConsoleSession,
        detection: &crate::project::Detection,
    ) -> Option<Self> {
        let key = match key_of(detection) {
            Ok(key) => key,
            Err(error) => {
                console.warn(&format!(
                    "this command can't share a run with identical ones: {error}"
                ));
                return None;
            }
        };
        // Unknown confinement is like no other. A pass is still shared.
        let (confinement, plain) = confinement()
            .ok()
            .or_else(|| Some((RunToken::mint()?.as_str().to_owned(), false)))?;
        Some(Self {
            share: Share { key, confinement },
            plain,
        })
    }

    pub(super) fn share(&self) -> &Share {
        &self.share
    }

    /// Enlist the waiters that want this very run, and record for them what the
    /// console prints from here on. The caller holds the global flock and has
    /// claimed its own record.
    pub(super) fn enlist(&self, console: &ConsoleSession, dir: &Path) {
        let (transcript, trouble) = match enlist(dir, &self.share, self.plain) {
            Ok(enlisted) => enlisted,
            Err(error) => (None, Some(error)),
        };
        if let Some(error) = trouble {
            console.warn(&format!(
                "cannot share this run with every identical command in the queue: {error}"
            ));
        }
        if let Some(transcript) = transcript {
            console.lock_msg(&format!(
                "{} queued with this one will print its result",
                crate::output::count(transcript.waiters, "identical command")
            ));
            console.record_transcript(transcript);
        }
    }

    /// End the transcript with the verdict. The caller still holds the lock.
    /// An interrupted run has none, so the next in line runs.
    pub(crate) fn commit(&self, console: &ConsoleSession, verdict: &ProcessVerdict<'_>) {
        let code = verdict.code();
        let Some(mut transcript) = console.take_transcript() else {
            return;
        };
        if code == EXIT_INTERRUPTED {
            return;
        }
        if let ProcessVerdict::Failure(error) = verdict {
            // The runner prints this itself, once it has let go of the lock.
            let (stream, text) = console.error_frame(&error.to_string());
            transcript.record(stream, &text);
        }
        if let Some(error) = transcript.finish(code) {
            // On stderr: `check --json` has printed its last line.
            console.warn_forced(&format!(
                "could not keep this run's output for the identical commands, so they run for \
                 themselves: {error}"
            ));
        }
    }
}

// A runner can enlist a waiter before the latter notices an install.
// Check the build at delivery, when both know which image they used.
fn image() -> io::Result<String> {
    let mut parts = Parts::new();
    // One build of brokkr answers for itself alone.
    let exe = fs::metadata("/proc/self/exe")?;
    for number in [exe.dev(), exe.ino(), exe.size()] {
        parts.add(&number.to_le_bytes());
    }
    parts.add(&exe.mtime().to_le_bytes());
    Ok(parts.finish())
}

pub(crate) fn key_of(detection: &crate::project::Detection) -> io::Result<String> {
    let mut parts = Parts::new();
    parts.add_file_identity(crate::startup::cwd()?)?;
    parts.add_file_identity(detection.project_root.as_path())?;
    parts.add_file_identity(detection.build_root.as_path())?;
    // Read before the wait, so a later edit must not reach an older reader.
    parts.add(detection.config_sources.composed().to_string().as_bytes());
    // Equal text in another file resolves its paths elsewhere.
    for origin in detection.config_sources.origins() {
        parts.add(origin.as_os_str().as_bytes());
    }
    parts.add(detection.config.resolved_benches().as_bytes());
    let argv = crate::startup::cli_argv().unwrap_or_default();
    parts.add(&(argv.len() as u64).to_le_bytes());
    for arg in argv.iter().skip(1) {
        parts.add(arg.as_bytes());
    }
    let environment = crate::startup::environment();
    add_environment(
        &mut parts,
        environment
            .iter()
            .map(|(name, value)| (name.as_bytes(), value.as_bytes())),
    );
    Ok(parts.finish())
}

fn add_environment<'a>(parts: &mut Parts, all: impl Iterator<Item = (&'a [u8], &'a [u8])>) {
    for (name, value) in all.filter(|(name, _)| !names_the_caller(name)) {
        parts.add(name);
        if name == b"PATH" {
            // Joined into one part, which an entry can't be mistaken for the
            // end of. Entries have no colon.
            let kept: Vec<&[u8]> = value
                .split(|byte| *byte == b':')
                .filter(|entry| !is_harness_dir(entry))
                .collect();
            // No entry and one empty entry join alike, and only the second means
            // the working directory.
            parts.add(&(kept.len() as u64).to_le_bytes());
            parts.add(&kept.join(&b':'));
        } else {
            parts.add(value);
        }
    }
}

/// A harness puts its own helpers on `PATH`, in a directory with a new name for
/// each session.
fn is_harness_dir(entry: &[u8]) -> bool {
    entry
        .split(|byte| *byte == b'/')
        .any(|component| matches!(component, b".codex" | b".claude"))
}

/// The kernel's fixed inode numbers for the namespaces it boots with. An older
/// kernel numbers the mount namespace otherwise, and then no run counts as
/// unconfined.
const BOOT_NAMESPACES: [(&str, u64); 4] = [
    ("/proc/self/ns/net", 0xEFFF_FFF9),
    ("/proc/self/ns/mnt", 0xEFFF_FFF8),
    ("/proc/self/ns/pid", 0xEFFF_FFFC),
    ("/proc/self/ns/user", 0xEFFF_FFFD),
];

/// A description of this process's confinement, and whether it has none: it is
/// in the host's own namespaces, with no filter and no harness's word for one. Namespace IDs are left out, since a harness makes new ones for each
/// command. Two sandboxes whose rules differ only inside a system call filter
/// or Landlock look alike here: neither can be read.
fn confinement() -> io::Result<(String, bool)> {
    let mut parts = Parts::new();
    for line in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        parts.add(stable_mount(line).as_bytes());
    }
    let uid_map = fs::read_to_string("/proc/self/uid_map")?;
    let uid_map: Vec<&str> = uid_map.split_whitespace().collect();
    parts.add(uid_map.join(" ").as_bytes());
    let status = fs::read_to_string("/proc/self/status")?;
    let mut plain = BOOT_NAMESPACES.iter().all(|(path, boot)| {
        crate::process::namespace_inode(path).is_some_and(|inode| inode.get() == *boot)
    });
    for line in status.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if matches!(name, "Seccomp" | "NoNewPrivs") {
            plain &= value.trim() == "0";
        }
        if name.starts_with("Seccomp") || name.starts_with("Cap") || name == "NoNewPrivs" {
            parts.add(line.as_bytes());
        }
    }
    parts.add(&fs::read("/proc/self/limits")?);
    for line in fs::read_to_string("/proc/self/net/dev")?.lines() {
        if let Some((interface, _)) = line.split_once(':') {
            parts.add(interface.trim().as_bytes());
        }
    }
    for (name, value) in crate::startup::environment() {
        if name
            .as_bytes()
            .starts_with(CONFINEMENT_ENV_PREFIX.as_bytes())
        {
            plain = false;
            parts.add(name.as_bytes());
            parts.add(value.as_bytes());
        }
    }
    Ok((parts.finish(), plain))
}

/// A `mountinfo` line without what is new for each mount namespace: the mount
/// and parent IDs, the propagation groups, and an anonymous device's number.
fn stable_mount(line: &str) -> String {
    let words: Vec<&str> = line.split(' ').collect();
    let mut kept = Vec::new();
    let mut optional = false;
    for (at, word) in words.iter().enumerate() {
        match at {
            0 | 1 => {}
            2 if word.starts_with("0:") => {}
            6.. if !optional => {
                // The optional fields end at a lone dash.
                if *word == "-" {
                    optional = true;
                }
            }
            _ => kept.push(*word),
        }
    }
    kept.join(" ")
}

fn out_path(dir: &Path, token: &RunToken) -> PathBuf {
    dir.join(format!("{}.{OUT_EXT}", token.as_str()))
}

fn stage_path(dir: &Path) -> io::Result<PathBuf> {
    let token = RunToken::mint().ok_or_else(|| io::Error::other("no entropy for a stage name"))?;
    Ok(dir.join(format!("{}.{PENDING_EXT}", token.as_str())))
}

/// Link a new transcript beside every live waiter with `share`'s key. `None`
/// when there is none. The error is the last of those that left a waiter out.
fn enlist(
    dir: &Path,
    share: &Share,
    plain: bool,
) -> io::Result<(Option<Transcript>, Option<io::Error>)> {
    let mut wanted = Vec::new();
    let mut trouble = None;
    let mut endings = Endings::default();
    for entry in queue::list(dir)? {
        if entry.standing != Standing::Waiting {
            continue;
        }
        let Some(theirs) = entry.record.ok().and_then(|record| record.share) else {
            continue;
        };
        // A verdict it has yet to pick up stays its own, also one that can't be
        // read right now: only the waiter may give it up.
        if theirs.key == share.key {
            match endings.has_one_for(dir, &entry.token, &theirs) {
                Ok(true) => {}
                Ok(false) => wanted.push(entry.token),
                Err(error) => trouble = Some(error),
            }
        }
    }
    if wanted.is_empty() {
        return Ok((None, trouble));
    }
    let stage = stage_path(dir)?;
    let mut transcript = Transcript::create(&stage, share, plain)?;
    for token in &wanted {
        match link_beside(dir, &stage, token) {
            Ok(true) => transcript.waiters += 1,
            Ok(false) => {}
            // It waits on and runs for itself.
            Err(error) => trouble = Some(error),
        }
    }
    queue::remove_if_present(&stage)?;
    Ok(((transcript.waiters > 0).then_some(transcript), trouble))
}

/// `false` when the waiter left meanwhile. It removes its own link as it goes,
/// but may have done so before this one was there.
fn link_beside(dir: &Path, stage: &Path, token: &RunToken) -> io::Result<bool> {
    let (link, out) = (stage_path(dir)?, out_path(dir, token));
    fs::hard_link(stage, &link)?;
    if let Err(error) = fs::rename(&link, &out) {
        queue::remove_if_present(&link)?;
        return Err(error);
    }
    let waits = queue::waits(dir, token)?;
    if !waits {
        queue::remove_if_present(&out)?;
    }
    Ok(waits)
}

/// The ends of the transcripts one enlistment looked at. Many waiters can be
/// linked to one, and it is read only once.
#[derive(Default)]
struct Endings(HashMap<(u64, u64), Option<Ending>>);

impl Endings {
    /// Whether `token` has a verdict it would take.
    fn has_one_for(&mut self, dir: &Path, token: &RunToken, theirs: &Share) -> io::Result<bool> {
        let mut file = match open_lock(&out_path(dir, token), LockAccess::ReadOnly) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if !has_end(&file)? {
            return Ok(false);
        }
        let meta = file.metadata()?;
        let id = (meta.dev(), meta.ino());
        if let Some(known) = self.0.get(&id) {
            return Ok(known.as_ref().is_some_and(|end| end.accepted_by(theirs)));
        }
        let ending = match Verdict::read(&mut file) {
            Ok(verdict) => Some(verdict.ending),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
            Err(error) => return Err(error),
        };
        let accepted = ending.as_ref().is_some_and(|end| end.accepted_by(theirs));
        self.0.insert(id, ending);
        Ok(accepted)
    }
}

/// Whether the transcript's runner still writes it.
fn is_written(file: &File) -> bool {
    matches!(try_shared(file), Ok(false))
}

/// The runner's side: a file that takes frames until its end or a failure. It
/// is flocked for as long as it is written, which keeps a queue sweep off its
/// staging names and tells a reader that the runner is alive.
pub(crate) struct Transcript {
    file: File,
    len: u64,
    /// Why a frame was lost. There must never be an end then.
    lost: Option<io::Error>,
    waiters: usize,
}

impl Transcript {
    fn create(path: &Path, share: &Share, plain: bool) -> io::Result<Self> {
        let image = image()?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)?;
        if !try_exclusive(&file)? {
            return Err(io::Error::other("a sweep took the new transcript"));
        }
        let mut transcript = Self {
            file,
            len: 0,
            lost: None,
            waiters: 0,
        };
        let mut header = vec![u8::from(plain)];
        header.extend_from_slice(image.as_bytes());
        header.extend_from_slice(share.confinement.as_bytes());
        transcript.frame(HEADER, &header);
        Ok(transcript)
    }

    pub(crate) fn record(&mut self, stream: Stream, text: &[u8]) {
        if text.is_empty() {
            return;
        }
        self.frame(
            match stream {
                Stream::Out => STDOUT,
                Stream::Err => STDERR,
            },
            text,
        );
    }

    fn frame(&mut self, kind: u8, payload: &[u8]) {
        if self.lost.is_some() {
            return;
        }
        let size = (FRAME_HEAD + payload.len()) as u64;
        // Every other frame leaves room for the end.
        let reserved = if kind == END { 0 } else { END_FRAME as u64 };
        let Some(length) = u32::try_from(payload.len())
            .ok()
            .filter(|_| self.len + size + reserved <= MAX_TRANSCRIPT_BYTES)
        else {
            self.lost = Some(io::Error::other("its output is too long to keep"));
            return;
        };
        let mut frame = Vec::with_capacity(FRAME_HEAD + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&length.to_le_bytes());
        frame.extend_from_slice(payload);
        self.lost = self.file.write_all(&frame).err();
        self.len += size;
    }

    /// Returns why there is no end, if there is none.
    pub(super) fn finish(mut self, code: i32) -> Option<io::Error> {
        let total = self.len + END_FRAME as u64;
        let mut payload = Vec::with_capacity(END_PAYLOAD);
        payload.extend_from_slice(&code.to_le_bytes());
        payload.extend_from_slice(END_MAGIC);
        payload.extend_from_slice(&total.to_le_bytes());
        self.frame(END, &payload);
        self.lost
    }
}

/// Whether the file ends as a finished transcript does. A fixed amount of
/// work, since admission asks under its mutex.
fn has_end(file: &File) -> io::Result<bool> {
    let len = file.metadata()?.len();
    let Some(at) = len.checked_sub(END_FRAME as u64) else {
        return Ok(false);
    };
    let mut frame = [0; END_FRAME];
    file.read_exact_at(&mut frame, at)?;
    let (head, payload) = frame.split_at(FRAME_HEAD);
    Ok(head[0] == END
        && head[1..] == END_LENGTH
        && payload[4..12] == *END_MAGIC
        && payload[12..] == len.to_le_bytes())
}

/// How a run ended, and where it ran.
#[derive(Debug)]
struct Ending {
    image: String,
    confinement: String,
    plain: bool,
    code: i32,
}

impl Ending {
    fn accepted_by(&self, waiter: &Share) -> bool {
        self.code == EXIT_SUCCESS || self.plain || self.confinement == waiter.confinement
    }
}

/// The first frame of `bytes`, and what follows it.
fn split_frame(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (head, rest) = bytes.split_at_checked(FRAME_HEAD)?;
    let length = u32::from_le_bytes(head[1..].try_into().ok()?);
    let (payload, rest) = rest.split_at_checked(usize::try_from(length).ok()?)?;
    Some((head[0], payload, rest))
}

/// A finished run, read whole and checked before anyone claims it.
#[derive(Debug)]
pub(crate) struct Verdict {
    ending: Ending,
    /// Every frame, already checked. Kept as read, since the frames can be
    /// millions of a few bytes each.
    bytes: Vec<u8>,
}

impl Verdict {
    fn read(file: &mut File) -> io::Result<Self> {
        let mut bytes = Vec::new();
        file.rewind()?;
        file.take(MAX_TRANSCRIPT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        let ending = Self::check(&bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "the transcript is damaged")
        })?;
        Ok(Self { ending, bytes })
    }

    /// The end counts only as a frame of its own that ends the file, so output
    /// that looks like one is still output.
    fn check(bytes: &[u8]) -> Option<Ending> {
        let (HEADER, header, mut rest) = split_frame(bytes)? else {
            return None;
        };
        let (plain, rest_header) = header.split_first()?;
        // The runner's SHA-256 digest in hex, then its confinement.
        let (image, confinement) = rest_header.split_at_checked(64)?;
        loop {
            let (kind, payload, after) = split_frame(rest)?;
            rest = after;
            match kind {
                STDOUT | STDERR => {}
                END if rest.is_empty() => {
                    return Some(Ending {
                        image: String::from_utf8(image.to_vec()).ok()?,
                        confinement: String::from_utf8(confinement.to_vec()).ok()?,
                        plain: *plain == 1,
                        code: i32::from_le_bytes(payload.get(..4)?.try_into().ok()?),
                    });
                }
                _ => return None,
            }
        }
    }

    /// Give the output to `write` in order, in pieces of one stream each.
    fn output(&self, mut write: impl FnMut(Stream, &[u8]) -> io::Result<()>) -> io::Result<()> {
        const PIECE: usize = 64 * 1024;
        let mut piece = Vec::new();
        let mut of = Stream::Out;
        let mut rest = self.bytes.as_slice();
        while let Some((kind, payload, after)) = split_frame(rest) {
            rest = after;
            let stream = match kind {
                STDOUT => Stream::Out,
                STDERR => Stream::Err,
                _ => continue,
            };
            if !piece.is_empty() && (stream != of || piece.len() >= PIECE) {
                write(of, &piece)?;
                piece.clear();
            }
            of = stream;
            if payload.len() >= PIECE {
                write(of, &piece)?;
                piece.clear();
                write(of, payload)?;
            } else {
                piece.extend_from_slice(payload);
            }
        }
        if piece.is_empty() {
            return Ok(());
        }
        write(of, &piece)
    }

    /// Print what the runner printed and end as it did.
    pub(crate) fn replay(&self, console: &ConsoleSession) -> Result<(), DevError> {
        self.output(|stream, text| console.replay(stream, text))?;
        match self.ending.code {
            EXIT_SUCCESS => Ok(()),
            code => Err(DevError::ExitCode(code)),
        }
    }
}

/// Where a waiter looks for the result of a run that enlisted it.
pub(super) struct Inbox {
    path: PathBuf,
    share: Share,
    /// The transcript this waiter turned down. Held open, so its inode can't
    /// come back as another run's.
    declined: Option<File>,
    announced: bool,
}

impl Inbox {
    pub(super) fn new(dir: &Path, token: &RunToken, share: Share) -> Self {
        Self {
            path: out_path(dir, token),
            share,
            declined: None,
            announced: false,
        }
    }

    /// The linked transcript, unless it is the one turned down.
    fn open(&self) -> io::Result<Option<File>> {
        let file = match open_lock(&self.path, LockAccess::ReadOnly) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if let Some(declined) = &self.declined {
            let (old, new) = (declined.metadata()?, file.metadata()?);
            if (old.dev(), old.ino()) == (new.dev(), new.ino()) {
                return Ok(None);
            }
        }
        Ok(Some(file))
    }

    /// Whether a finished run is still to be looked at. Admission asks this
    /// with the lock in hand. An error answers no: the waiter then runs, and
    /// can't keep the queue waiting over a file it can't read.
    pub(super) fn has_news(&self) -> bool {
        matches!(self.open(), Ok(Some(file)) if has_end(&file).unwrap_or(false))
    }

    /// A finished run this waiter takes. One it doesn't take, or can't read,
    /// is remembered as turned down.
    pub(super) fn verdict(&mut self, console: &ConsoleSession) -> Option<Verdict> {
        let mut file = self.open().ok()??;
        if !has_end(&file).unwrap_or(false) {
            if !self.announced && is_written(&file) {
                self.announced = true;
                console.lock_msg(
                    "an identical command that queued with this one is running; its result will \
                     be printed here too",
                );
            }
            return None;
        }
        self.announced = false;
        // Asked before the read: a transcript that was finished then can't
        // have changed under it.
        let growing = is_written(&file);
        match Verdict::read(&mut file) {
            Ok(verdict) if image().as_ref().ok() != Some(&verdict.ending.image) => {}
            Ok(verdict) if verdict.ending.accepted_by(&self.share) => return Some(verdict),
            Ok(_) => console.lock_msg(
                "the identical command failed in a different sandbox, so this one runs for itself",
            ),
            // Output can look like an end for as long as more can follow it.
            Err(error) if error.kind() == io::ErrorKind::InvalidData && growing => return None,
            Err(error) => console.warn(&format!(
                "cannot read the identical command's result: {error}; this one runs for itself"
            )),
        }
        self.declined = Some(file);
        None
    }
}

/// Whether an identical command is running for the waiter `token` right now.
pub(super) fn enlisted(dir: &Path, token: &RunToken) -> bool {
    open_lock(&out_path(dir, token), LockAccess::ReadOnly).is_ok_and(|file| is_written(&file))
}

#[cfg(test)]
pub(super) fn enlist_for_tests(dir: &Path, share: &Share) -> Transcript {
    enlist(dir, share, false)
        .ok()
        .and_then(|(transcript, _)| transcript)
        .unwrap_or_else(|| panic!("a waiter to enlist"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::lockfile::queue::{Cancel, Ticket, WaiterRecord, cancel};
    use crate::lockfile::schema::{Identity, Scope};

    fn scratch(name: &str) -> PathBuf {
        crate::test_scratch::SCRATCH.dir("lock_share", name)
    }

    fn join(dir: &Path, share: &Share) -> (Ticket, Inbox) {
        let id = brokkr_lock::AcqId::mint().unwrap();
        let record = WaiterRecord {
            identity: Identity::capture(
                Scope::new(Some("p"), Path::new("/root")),
                "check".into(),
                "check".into(),
            ),
            joined_ms: 1,
            share: Some(share.clone()),
        };
        let console = ConsoleSession::new();
        let ticket = Ticket::join(&console, dir, &id, &record, false).unwrap();
        let inbox = ticket.inbox(share.clone());
        (ticket, inbox)
    }

    fn sandbox(name: &str) -> Share {
        Share::for_tests("key", name)
    }

    fn begin(dir: &Path, share: &Share, plain: bool) -> Option<Transcript> {
        let (transcript, trouble) = enlist(dir, share, plain).unwrap();
        assert!(trouble.is_none());
        transcript
    }

    fn printed(verdict: &Verdict) -> Vec<(Stream, Vec<u8>)> {
        let mut all = Vec::new();
        verdict
            .output(|stream, text| {
                all.push((stream, text.to_vec()));
                Ok(())
            })
            .unwrap();
        all
    }

    fn look(inbox: &mut Inbox) -> Option<Verdict> {
        inbox.verdict(&ConsoleSession::new())
    }

    #[test]
    fn every_enlisted_waiter_gets_the_same_output_and_code() {
        let dir = scratch("same");
        let mine = sandbox("a");
        let mut waiters = [join(&dir, &mine), join(&dir, &mine)];
        let (_other, mut other) = join(&dir, &Share::for_tests("another key", "a"));
        let mut transcript = begin(&dir, &mine, false).unwrap();
        assert_eq!(transcript.waiters, 2);
        let (_late, mut late) = join(&dir, &mine);
        transcript.record(Stream::Out, b"one\n");
        transcript.record(Stream::Err, b"two\n");
        for (_, inbox) in &mut waiters {
            assert!(!inbox.has_news() && look(inbox).is_none(), "still running");
        }
        transcript.finish(7);
        for (ticket, inbox) in &mut waiters {
            assert!(inbox.has_news());
            let verdict = look(inbox).unwrap();
            assert_eq!(verdict.ending.code, 7);
            assert_eq!(
                printed(&verdict),
                [
                    (Stream::Out, b"one\n".to_vec()),
                    (Stream::Err, b"two\n".to_vec())
                ]
            );
            assert!(ticket.claim().unwrap());
        }
        assert!(look(&mut other).is_none() && look(&mut late).is_none());
    }

    #[test]
    fn a_run_without_a_verdict_leaves_its_waiters_to_the_next_one() {
        let dir = scratch("lost");
        let mine = sandbox("a");
        let (_b, mut b) = join(&dir, &mine);
        let (_c, mut c) = join(&dir, &mine);
        let mut died = begin(&dir, &mine, false).unwrap();
        died.record(Stream::Out, b"half\n");
        let token = queue::list(&dir).unwrap().remove(1).token;
        assert!(enlisted(&dir, &token));
        drop(died);
        assert!(!enlisted(&dir, &token), "nobody runs for it");
        assert!(!b.has_news() && look(&mut b).is_none());
        // B runs now, with its record claimed.
        drop(_b);
        let next = begin(&dir, &mine, false).unwrap();
        assert_eq!(next.waiters, 1);
        next.finish(0);
        let verdict = look(&mut c).unwrap();
        assert!(printed(&verdict).is_empty(), "nothing of the run that died");
    }

    #[test]
    fn a_sandboxed_failure_stays_among_its_equals_and_a_pass_does_not() {
        for (runner, plain, code, taken) in [
            ("a", false, 0, true),
            ("a", false, 1, false),
            ("b", false, 1, true),
            ("a", true, 1, true),
        ] {
            let dir = scratch(&format!("sandbox-{runner}-{plain}-{code}"));
            let (_ticket, mut inbox) = join(&dir, &sandbox("b"));
            let run = begin(&dir, &sandbox(runner), plain).unwrap();
            run.finish(code);
            assert_eq!(look(&mut inbox).is_some(), taken, "{runner} {plain} {code}");
            assert_eq!(inbox.has_news(), taken, "a declined run is no news");
        }
    }

    #[test]
    fn a_verdict_not_picked_up_yet_outlives_the_next_runner() {
        let dir = scratch("preserved");
        let mine = sandbox("a");
        let (_ticket, mut inbox) = join(&dir, &mine);
        let mut first = begin(&dir, &mine, false).unwrap();
        first.record(Stream::Out, b"first\n");
        first.finish(1);
        assert!(begin(&dir, &mine, false).is_none());
        assert_eq!(look(&mut inbox).unwrap().ending.code, 1);

        // One the waiter would not take is replaced, also after it looked.
        let (_other, mut other) = join(&dir, &sandbox("b"));
        begin(&dir, &mine, false).unwrap().finish(1);
        assert!(look(&mut other).is_none());
        begin(&dir, &mine, false).unwrap().finish(0);
        assert_eq!(look(&mut other).unwrap().ending.code, 0);
    }

    #[test]
    fn a_cancelled_waiter_cannot_claim_a_result() {
        let dir = scratch("cancelled");
        let mine = sandbox("a");
        let (ticket, mut inbox) = join(&dir, &mine);
        begin(&dir, &mine, false).unwrap().finish(0);
        assert!(look(&mut inbox).is_some());
        let token = queue::list(&dir).unwrap().remove(0).token;
        assert!(matches!(
            cancel(&dir, &token).unwrap(),
            Cancel::Committed(_)
        ));
        assert!(!ticket.claim().unwrap());
        drop(ticket);
        assert!(!out_path(&dir, &token).exists());
    }

    #[test]
    fn a_damaged_or_oversized_transcript_never_delivers() {
        let dir = scratch("damaged");
        let mine = sandbox("a");
        let (_ticket, mut inbox) = join(&dir, &mine);
        let mut lossy = begin(&dir, &mine, false).unwrap();
        lossy.len = MAX_TRANSCRIPT_BYTES;
        lossy.record(Stream::Out, b"too much");
        lossy.len = 0;
        lossy.finish(0);
        assert!(!inbox.has_news(), "a lost frame rules out an end");

        // An end over a body that does not parse is looked at once.
        let mut bad = begin(&dir, &mine, false).unwrap();
        bad.frame(9, b"unknown");
        bad.finish(0);
        assert!(inbox.has_news());
        assert!(look(&mut inbox).is_none());
        assert!(!inbox.has_news(), "it does not hold up the queue");
    }

    #[test]
    fn output_that_looks_like_an_end_does_not_hide_the_real_one() {
        let dir = scratch("fake-end");
        let mine = sandbox("a");
        let (_ticket, mut inbox) = join(&dir, &mine);
        let mut run = begin(&dir, &mine, false).unwrap();
        let mut fake = vec![END];
        fake.extend_from_slice(&END_LENGTH);
        fake.extend_from_slice(&0i32.to_le_bytes());
        fake.extend_from_slice(END_MAGIC);
        let total = run.len + (FRAME_HEAD + END_FRAME) as u64;
        fake.extend_from_slice(&total.to_le_bytes());
        run.record(Stream::Out, &fake);
        assert!(has_end(&inbox.open().unwrap().unwrap()).unwrap());
        assert!(look(&mut inbox).is_none(), "the runner still writes");
        run.finish(3);
        let verdict = look(&mut inbox).unwrap();
        assert_eq!((verdict.ending.code, &printed(&verdict)[0].1), (3, &fake));
    }

    #[test]
    fn a_transcript_can_use_its_whole_allowance() {
        let dir = scratch("cap");
        let mine = sandbox("a");
        let (_ticket, inbox) = join(&dir, &mine);
        for (over, finished) in [(0, true), (1, false)] {
            let mut run = begin(&dir, &mine, false).unwrap();
            let head = run.len;
            // A sparse body, so the test does not write it all.
            let body = MAX_TRANSCRIPT_BYTES - END_FRAME as u64 - (FRAME_HEAD + 1) as u64 + over;
            run.file.set_len(body).unwrap();
            run.file.seek(io::SeekFrom::Start(body)).unwrap();
            run.len = body;
            assert!(head < body);
            run.record(Stream::Out, b"x");
            run.finish(1);
            assert_eq!(inbox.has_news(), finished, "over by {over}");
        }
    }

    #[test]
    fn the_verdict_ends_with_the_error_the_runner_prints_last() {
        let dir = scratch("commit");
        let mine = sandbox("a");
        let run = |result: Result<(), DevError>| {
            let (_ticket, mut inbox) = join(&dir, &mine);
            let console = ConsoleSession::new();
            let shared = SharedRun {
                share: mine.clone(),
                plain: false,
            };
            shared.enlist(&console, &dir);
            console.warn_forced("something");
            shared.commit(&console, &ProcessVerdict::from_result(&result));
            look(&mut inbox)
        };
        let failed = run(Err(DevError::Config("no such thing".into()))).unwrap();
        assert_eq!(failed.ending.code, 1);
        assert_eq!(
            printed(&failed),
            [
                (
                    Stream::Err,
                    ["[warn", "]    something\n"].concat().into_bytes()
                ),
                (
                    Stream::Out,
                    format!("[error]   {}\n", DevError::Config("no such thing".into()))
                        .into_bytes()
                ),
            ]
        );
        assert_eq!(run(Err(DevError::ExitCode(11))).unwrap().ending.code, 11);
        assert_eq!(run(Ok(())).unwrap().ending.code, 0);
        assert!(run(Err(DevError::Interrupted)).is_none());
    }

    #[test]
    fn a_waiter_that_leaves_during_enlistment_leaves_no_link() {
        let dir = scratch("gone");
        let mine = sandbox("a");
        let (ticket, _inbox) = join(&dir, &mine);
        let token = queue::list(&dir).unwrap().remove(0).token;
        let stage = stage_path(&dir).unwrap();
        let _run = Transcript::create(&stage, &mine, false).unwrap();
        assert!(link_beside(&dir, &stage, &token).unwrap());
        assert!(enlisted(&dir, &token));
        drop(ticket);
        assert!(!link_beside(&dir, &stage, &token).unwrap());
        assert!(!out_path(&dir, &token).exists());
    }

    #[test]
    fn a_setting_that_moves_to_another_file_changes_the_key() {
        let root = scratch("config-origin");
        for dir in ["a", "b"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("brokkr.toml"),
            "include = ['a/s.toml', 'b/s.toml']\nproject = 'demo'\n",
        )
        .unwrap();
        let key = |in_a: &str, in_b: &str| {
            fs::write(root.join("a/s.toml"), in_a).unwrap();
            fs::write(root.join("b/s.toml"), in_b).unwrap();
            let console = ConsoleSession::new();
            let detection =
                crate::project::Detection::load(&console, root.clone(), root.clone()).unwrap();
            key_of(&detection).unwrap()
        };
        let first = key("bench_tests = 'tests'\n", "");
        assert_eq!(key("bench_tests = 'tests'\n", ""), first);
        assert_ne!(key("", "bench_tests = 'tests'\n"), first);
    }

    #[test]
    fn a_mount_is_described_without_its_namespace() {
        assert_eq!(
            stable_mount("36 35 0:33 / /tmp rw,nosuid shared:7 master:1 - tmpfs tmpfs rw"),
            "/ /tmp rw,nosuid tmpfs tmpfs rw"
        );
        assert_eq!(
            stable_mount("36 35 98:0 /a /mnt ro - ext4 /dev/x rw"),
            "98:0 /a /mnt ro ext4 /dev/x rw"
        );
    }

    #[test]
    fn only_the_callers_own_names_are_left_out_of_the_key() {
        for name in ["CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID", "AI_AGENT", "_"] {
            assert!(names_the_caller(name.as_bytes()), "{name}");
        }
        let key = |all: &[(&str, &str)]| {
            let mut parts = Parts::new();
            let all = all.iter().map(|(n, v)| (n.as_bytes(), v.as_bytes()));
            add_environment(&mut parts, all);
            parts.finish()
        };
        let plain = key(&[("RUST_LOG", "info")]);
        assert_eq!(
            key(&[("CODEX_THREAD_ID", "1"), ("RUST_LOG", "info")]),
            plain
        );
        assert_ne!(key(&[("RUST_LOG", "debug")]), plain);
        assert_ne!(
            key(&[("RUST_LOG", "info"), ("UPDATE_SNAPSHOTS", "1")]),
            plain
        );
        let path = |entries: &str| key(&[("PATH", entries)]);
        assert_eq!(
            path("/home/a/.codex/tmp/arg0-linux/codex-arg0Gk3:/usr/bin"),
            path("/home/a/.codex/tmp/arg0-linux/codex-arg0cRC:/usr/bin")
        );
        assert_ne!(path("/opt/tool:/usr/bin"), path("/usr/bin"));
        assert_ne!(
            path("/home/a/.codex/helpers"),
            path("/home/a/.codex/helpers:")
        );
        assert_ne!(
            key(&[("PATH", "/usr/bin::PROFILE")]),
            key(&[("PATH", "/usr/bin"), ("PROFILE", "")]),
            "an entry is not the next variable"
        );
        assert_ne!(path("/usr/bin:/opt/tool"), path("/opt/tool:/usr/bin"));
        for name in ["RUST_LOG", "UPDATE_SNAPSHOTS", "PATH", "HOME", "CARGO_HOME"] {
            assert!(!names_the_caller(name.as_bytes()), "{name}");
        }
    }
}
