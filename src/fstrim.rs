//! Trimming a filesystem under the brokkr lock: `brokkr fstrim` and the bench
//! trim reset both come through here.
//!
//! The privileged step is `brokkr-fstrim` (`src/bin/fstrim_helper.rs`),
//! installed by the operator at [`HELPER_PATH`]. The install chain is walked
//! once per use through held `O_PATH` descriptors without following links,
//! each directory and the file root-owned and writable by nobody else, into
//! a pinned [`Helper`]; the probe and every trim of that use run that one
//! inode, executed through `/proc/self/fd`, so a replacement of the path
//! after the walk is never run.
//!
//! The helper gets the target as an open directory descriptor and a
//! duplicate of the held flock's descriptor, both above the spawn's own
//! descriptors. Exclusion rests on that duplicate, not on the reap: the
//! supervisor reaps the helper on every ordinary ending, and on a wait
//! failure, an unwind or a killed brokkr the duplicate keeps the lock held
//! until the helper exits. Its stdout is one line per stage; [`parse`]
//! accepts only the complete lines of an in-order transcript, so a stopped
//! run keeps exactly the stages it finished.

use crate::output::ConsoleSession;
use std::ffi::OsStr;
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::build_info::companions::{FSTRIM, FSTRIM_PATH};
use crate::error::DevError;
use crate::output::child::{ChildLimit, Ending};
use brokkr_bench_store::Reset;
use brokkr_exec_fd::{clear_close_on_exec, duplicate_for_child};

#[path = "fstrim_wire.rs"]
mod wire;
use wire::{EXIT_FAILED, EXIT_OK, Line, PROBE, TRIM, VERSION as PROTOCOL, decimal};

/// The privileged copy has a fixed deployment path. The shipped copy
/// supplies the bytes for installation and has no role in trim execution.
#[cfg(not(test))]
pub(crate) const HELPER_PATH: &str = FSTRIM_PATH;
/// Under test, a path nothing installs: no test ever trims a real
/// filesystem, whatever the host has installed.
#[cfg(test)]
pub(crate) const HELPER_PATH: &str = "/usr/local/libexec/brokkr-fstrim-never-installed";

brokkr_policy::declare! {
    pub(crate) FSTRIM_POLICIES in "src/fstrim.rs" {
        const PROBE_TIMEOUT: Seconds = 3;
        "Trim helper probe deadline";
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "the function is a `map_err` callback receiving the error by value"
)]
fn install_error(why: String) -> String {
    format!(
        "{why}. Copy {FSTRIM} from the directory where you installed brokkr to {FSTRIM_PATH} \
         as root and set cap_sys_admin+ep (brokkr man fstrim)"
    )
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

fn stat_fd(fd: &OwnedFd) -> std::io::Result<libc::stat> {
    // SAFETY: a zeroed out-struct and a valid descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) } != 0 {
        return Err(last_error());
    }
    Ok(st)
}

fn openat(dir: Option<&OwnedFd>, name: &[u8], flags: i32) -> std::io::Result<OwnedFd> {
    let c = std::ffi::CString::new(name).map_err(|_| std::io::Error::other("NUL in path"))?;
    let base = dir.map_or(libc::AT_FDCWD, std::os::fd::AsRawFd::as_raw_fd);
    // SAFETY: a valid C string and a valid or AT_FDCWD base.
    let fd = unsafe { libc::openat(base, c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last_error());
    }
    // SAFETY: openat just returned this descriptor, owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether a node is root-owned and writable by root alone.
fn trusted(st: &libc::stat) -> bool {
    st.st_uid == 0 && st.st_mode & 0o022 == 0
}

/// The validated helper: an `O_PATH` descriptor on the installed inode.
pub(crate) struct Helper {
    fd: OwnedFd,
}

/// Walk [`HELPER_PATH`] from `/` through held descriptors, refusing a link,
/// a node not owned by root, or one anyone else may write.
fn open_helper() -> Result<Helper, String> {
    let mut dir = openat(None, b"/", libc::O_PATH | libc::O_DIRECTORY)
        .map_err(|e| format!("cannot open /: {e}"))?;
    let mut walked = String::new();
    let parts: Vec<&str> = HELPER_PATH.split('/').filter(|p| !p.is_empty()).collect();
    let check = |fd: &OwnedFd, at: &str| -> Result<libc::stat, String> {
        let st = stat_fd(fd).map_err(|e| format!("cannot stat {at}: {e}"))?;
        if !trusted(&st) {
            return Err(format!(
                "{at} is not root-owned and writable by root alone, so the helper below it \
                 cannot be trusted"
            ));
        }
        Ok(st)
    };
    check(&dir, "/")?;
    for (i, part) in parts.iter().enumerate() {
        walked.push('/');
        walked.push_str(part);
        let last = i + 1 == parts.len();
        let flags = if last {
            libc::O_PATH | libc::O_NOFOLLOW
        } else {
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_DIRECTORY
        };
        let next = openat(Some(&dir), part.as_bytes(), flags).map_err(|e| {
            if e.raw_os_error() == Some(libc::ENOENT) {
                format!("{walked} does not exist")
            } else {
                format!("cannot open {walked}: {e}")
            }
        })?;
        let st = check(&next, &walked)?;
        if last && st.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(format!("{walked} is not a regular file"));
        }
        dir = next;
    }
    Ok(Helper { fd: dir })
}

/// The probe checks the effective capability. Filesystem and device support
/// can fail later, when the helper attempts the actual operations.
enum Probe<'a> {
    Ready,
    WithoutCapability(&'a str),
    OtherProtocol(u32),
}

fn parse_probe<'a>(text: &'a str, ending: &Ending, cut: bool) -> Result<Probe<'a>, String> {
    if !matches!(ending, Ending::Exited(EXIT_OK | EXIT_FAILED)) {
        return Err(format!(
            "{HELPER_PATH} {PROBE} ended as {}",
            ending_words(ending)
        ));
    }
    if cut {
        return Err(format!("{HELPER_PATH} {PROBE} output was cut"));
    }
    let (lines, tail) = complete_lines(text);
    // Read the version first so another protocol can explain its mismatch
    // even when its capability line has a different form.
    let protocol = match lines.first().and_then(|line| Line::parse(line)) {
        Some(Line::Version(version)) => Some(version),
        _ => None,
    };
    if let Some(version) = protocol
        && version != PROTOCOL
    {
        return Ok(Probe::OtherProtocol(version));
    }
    if tail || lines.len() != 2 {
        return Err(format!(
            "{HELPER_PATH} {PROBE} printed {} line(s){}, expected 2",
            lines.len(),
            if tail { " and a partial one" } else { "" }
        ));
    }
    if protocol.is_none() {
        return Err(format!(
            "{HELPER_PATH} {PROBE} gave an invalid protocol line"
        ));
    }
    let detail = lines[1];
    match (ending, Line::parse(detail)) {
        (Ending::Exited(EXIT_OK), Some(Line::CapEffective)) => Ok(Probe::Ready),
        (Ending::Exited(EXIT_FAILED), Some(Line::CapAbsent | Line::CapUnknown(_))) => {
            Ok(Probe::WithoutCapability(detail))
        }
        _ => Err(format!(
            "{HELPER_PATH} {PROBE} gave an invalid capability result ({})",
            ending_words(ending)
        )),
    }
}

fn probe_status(console: &ConsoleSession, helper: &Helper) -> Result<(), String> {
    let hold = crate::lockfile::live_hold();
    let out = run_helper(
        console,
        helper,
        &[PROBE],
        &[],
        ChildLimit::Wall(PROBE_TIMEOUT),
        hold.as_ref(),
    )
    .map_err(|e| format!("{HELPER_PATH} could not run: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    match parse_probe(&text, &out.ending, out.output_cut || out.stdout_truncated) {
        Ok(Probe::Ready) => Ok(()),
        Ok(Probe::OtherProtocol(version)) => Err(format!(
            "{HELPER_PATH} speaks protocol {version}, this brokkr {PROTOCOL}"
        )),
        Ok(Probe::WithoutCapability(detail)) => Err(format!(
            "{HELPER_PATH} runs without CAP_SYS_ADMIN ({detail})"
        )),
        Err(why) => Err(match stderr_line(&out.stderr) {
            Some(detail) => format!("{why}: {detail}"),
            None => why,
        }),
    }
}

/// Pin the installed helper and probe it: its install validated, its
/// protocol this brokkr's, and CAP_SYS_ADMIN effective. The returned
/// [`Helper`] is the inode every trim of this use runs. `Err` is the
/// refusal text.
pub(crate) fn require_ready(console: &ConsoleSession) -> Result<Helper, String> {
    let helper = open_helper().map_err(install_error)?;
    probe_status(console, &helper).map_err(install_error)?;
    Ok(helper)
}

/// The `brokkr env` row: whether a trim could run, and if not, why.
pub(crate) fn env_status(console: &ConsoleSession) -> String {
    match open_helper().and_then(|h| probe_status(console, &h)) {
        Err(why) => format!("unavailable: {why}"),
        Ok(_) => format!("{HELPER_PATH} (protocol {PROTOCOL}, cap_sys_admin, ext4 only)"),
    }
}

/// Spawn the helper through its validated descriptor with `inherit` made
/// inheritable in the child, and supervise it to its reap.
fn run_helper(
    console: &ConsoleSession,
    helper: &Helper,
    args: &[&str],
    inherit: &[i32],
    limit: ChildLimit,
    hold: Option<&crate::lockfile::LockGuard>,
) -> std::io::Result<crate::output::child::SupervisedChild> {
    use std::os::unix::process::CommandExt as _;
    let exe = duplicate_for_child(helper.fd.as_fd())?;
    let mut command = crate::process::spawn::ChildPolicy::plain_command(format!(
        "/proc/self/fd/{}",
        exe.as_raw_fd()
    ));
    command.arg0(FSTRIM).args(args);
    command.stdin(std::process::Stdio::null());
    crate::process::spawn::capture_stdio(&mut command);
    let keep = inherit.to_vec();
    // SAFETY: only fcntl on descriptors prepared before the fork.
    unsafe {
        command.pre_exec(move || {
            for &fd in &keep {
                clear_close_on_exec(fd)?;
            }
            Ok(())
        });
    }
    crate::process::spawn::ChildPolicy::plain().apply_runtime_policy(console, &mut command);
    let _interrupts = crate::shutdown::SigtermGuard::install(console);
    let start = std::time::Instant::now();
    let child =
        crate::process::spawn::spawn(console, command, None).map_err(|error| match error {
            DevError::Spawn { error, .. } => error,
            DevError::Interrupted => {
                std::io::Error::new(std::io::ErrorKind::Interrupted, "interrupted")
            }
            other => std::io::Error::other(other.to_string()),
        })?;
    let registration = hold.and_then(|hold| hold.register_child(console, child.id()));
    let run = crate::output::child::supervise_child(
        console,
        child,
        FSTRIM,
        start,
        limit,
        crate::shutdown::ChildIsolation::Inherit,
        crate::output::child::ChildOptions::DEFAULT,
        |_| None,
    );
    drop(registration);
    drop(exe);
    Ok(run)
}

/// One stage the helper reported, as the bench store keeps it.
pub(crate) use brokkr_bench_store::ResetStage as Stage;

/// What one trim of one filesystem did, as the helper reported it.
#[derive(Debug, Clone)]
pub(crate) struct Trim {
    /// The helper's protocol, from its first line.
    pub protocol: Option<u32>,
    /// `MAJOR:MINOR` of the filesystem, as the helper read it from the
    /// descriptor.
    pub target: Option<String>,
    /// The filesystem's `f_fsid` in hex, evidence beside the device (ext4
    /// derives it from the volume UUID, so clones share it).
    pub fsid: Option<String>,
    /// Whether the helper saw the flock on its descriptor; `false` when
    /// procfs could not tell, which is only a diagnostic.
    pub lock_seen: bool,
    pub sync: Stage,
    pub trim: Stage,
    /// The length FITRIM returned: what the filesystem reports it passed to
    /// discard, not what the device discarded.
    pub reported_bytes: Option<u64>,
    /// A refusal before the stages: wrong filesystem, not a directory.
    pub refused: Option<String>,
    /// The first line that broke the transcript's order or form; nothing
    /// after it was read.
    pub malformed: Option<String>,
    /// Whether the capture was cut or truncated, so lines may be missing.
    pub output_cut: bool,
    ending: Ending,
    stderr: Option<String>,
}

impl Trim {
    /// A finished, well-formed run of this brokkr's protocol: every stage in
    /// order and successful, nothing cut, exit 0.
    pub(crate) fn completed(&self) -> bool {
        matches!(self.ending, Ending::Exited(EXIT_OK))
            && self.protocol == Some(PROTOCOL)
            && self.target.is_some()
            && self.refused.is_none()
            && self.malformed.is_none()
            && !self.output_cut
            && matches!(self.sync, Stage::Ok { .. })
            && matches!(self.trim, Stage::Ok { .. })
            && self.reported_bytes.is_some()
    }

    pub(crate) fn interrupted(&self) -> bool {
        matches!(self.ending, Ending::Interrupted)
    }

    /// The bench store's record of this trim, through `path`, between two
    /// boot-clock readings.
    pub(crate) fn to_reset(
        &self,
        path: &Path,
        started_us: Option<i64>,
        ended_us: Option<i64>,
    ) -> Reset {
        Reset {
            procedure: brokkr_bench_store::RESET_TRIM_V1.to_owned(),
            path: path.display().to_string(), // display-contract: stored reset path
            target: self.target.clone(),
            fsid: self.fsid.clone(),
            lock_seen: self.lock_seen,
            sync: self.sync.clone(),
            trim: self.trim.clone(),
            reported_bytes: self.reported_bytes,
            refused: self.refused.clone(),
            malformed: self.malformed.clone(),
            output_cut: self.output_cut,
            reap_unconfirmed: self.reap_unconfirmed(),
            ending: self.ending_description(),
            completed: self.completed(),
            started_us,
            ended_us,
        }
    }

    /// The helper may still hold the inherited lock. Start no other trim.
    fn reap_unconfirmed(&self) -> bool {
        matches!(self.ending, Ending::WaitFailed(_))
    }

    fn ending_description(&self) -> String {
        let ending = ending_words(&self.ending);
        match (&self.ending, &self.stderr) {
            (Ending::Exited(code), Some(detail)) if *code != EXIT_OK => {
                format!("{ending}: {detail}")
            }
            _ => ending,
        }
    }

    /// One line for the console.
    pub(crate) fn describe(&self) -> String {
        if let Some(why) = &self.refused {
            return format!("refused: {why}");
        }
        if let Some(line) = &self.malformed {
            return format!(
                "unreadable helper output at {line:?} ({})",
                self.ending_description()
            );
        }
        let stage = |name: &str, s: &Stage| match s {
            Stage::Ok { ns } => format!(
                "{name} {}",
                crate::output::format_duration(std::time::Duration::from_nanos(*ns))
            ),
            Stage::Failed { errno } => format!(
                "{name} failed: {}",
                std::io::Error::from_raw_os_error(*errno)
            ),
            Stage::Unreported => format!("{name} unreported"),
        };
        let mut text = format!(
            "{}, {}",
            stage("sync", &self.sync),
            stage("trim", &self.trim)
        );
        if let Some(bytes) = self.reported_bytes {
            text.push_str(&format!(
                ", FITRIM reported {}",
                crate::output::format_bytes(bytes)
            ));
        }
        if !self.completed() {
            text.push_str(&format!(" ({})", self.ending_description()));
        }
        text
    }
}

fn ending_words(ending: &Ending) -> String {
    match ending {
        Ending::Exited(EXIT_OK) => Reset::EXIT_SUCCESS.to_owned(),
        Ending::Exited(code) => format!("exit {code}"),
        Ending::Signalled(sig) => format!("signal {sig}"),
        Ending::Interrupted => "interrupted".to_owned(),
        Ending::StopMarker(m) => format!("stopped at {m}"),
        Ending::Deadline(d) => format!("deadline {}", crate::output::format_duration(*d)),
        Ending::WaitFailed(why) => format!("wait failed: {why}"),
    }
}

/// Keep the helper's first short, complete diagnostic without rendering
/// control characters or all of a potentially large capture.
fn stderr_line(stderr: &[u8]) -> Option<&str> {
    let end = stderr.iter().take(256).position(|&b| b == b'\n')?;
    let line = std::str::from_utf8(&stderr[..end]).ok()?;
    (!line.is_empty() && !line.chars().any(char::is_control)).then_some(line)
}

/// The lines a run printed whole, and whether a partial line followed them:
/// a last line without its newline was cut mid-write and is no record.
fn complete_lines(text: &str) -> (Vec<&str>, bool) {
    let mut lines: Vec<&str> = text.split('\n').collect();
    // The piece after the last newline: empty when the text ended with one,
    // else a partial line.
    let tail = lines.pop().is_some_and(|t| !t.is_empty());
    (lines, tail)
}

/// `MAJOR:MINOR` as the helper prints a device, as a `dev_t`.
fn parse_dev(text: &str) -> Option<u64> {
    // The live check needs u32 device components for makedev. The store
    // retains its historical digit-only validation for reset documents.
    let (major, minor) = text.split_once(':')?;
    Some(libc::makedev(decimal(major)?, decimal(minor)?))
}

/// An `f_fsid` as the helper prints it: sixteen lowercase hex digits.
fn is_fsid(text: &str) -> bool {
    text.len() == 16
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Where the transcript stands: which line the helper prints next.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    Version,
    Lock,
    Target,
    Sync,
    Trim,
    /// A terminal line was read (a refusal, a failure, the trim): nothing
    /// may follow.
    End,
}

/// Parse the helper's transcript strictly: complete lines only, in the
/// order it prints them, each in its exact form, the target the device
/// `expected` (when given) names. The first line out of order or form is
/// kept as `malformed` and ends the reading, so a run is credited only with
/// the stages a well-formed prefix reports; a partial line after them
/// counts as a cut capture, which no completed run has.
fn parse(stdout: &str, ending: Ending, output_cut: bool, expected: Option<u64>) -> Trim {
    let (lines, tail) = complete_lines(stdout);
    let mut trim = Trim {
        protocol: None,
        target: None,
        fsid: None,
        lock_seen: false,
        sync: Stage::Unreported,
        trim: Stage::Unreported,
        reported_bytes: None,
        refused: None,
        malformed: None,
        output_cut: output_cut || tail,
        ending,
        stderr: None,
    };
    let mut next = Next::Version;
    for line in lines {
        let parsed = match (next, Line::parse(line)) {
            // The helper refuses only before its lock line: usage, protocol,
            // capability, target.
            (Next::Version | Next::Lock, Some(Line::Refused(why))) => {
                trim.refused = Some(why.to_owned());
                Some(Next::End)
            }
            (Next::Version, Some(Line::Version(v))) => {
                trim.protocol = Some(v);
                if v != PROTOCOL {
                    break;
                }
                Some(Next::Lock)
            }
            (Next::Lock, Some(Line::LockHeld)) => {
                trim.lock_seen = true;
                Some(Next::Target)
            }
            (Next::Lock, Some(Line::LockUnverified)) => Some(Next::Target),
            (Next::Target, Some(Line::Target { device, fsid }))
                if is_fsid(fsid)
                    && parse_dev(device).is_some_and(|d| expected.is_none_or(|e| e == d)) =>
            {
                trim.target = Some(device.to_owned());
                trim.fsid = Some(fsid.to_owned());
                Some(Next::Sync)
            }
            (Next::Sync, Some(Line::SyncOk(ns))) => {
                trim.sync = Stage::Ok { ns };
                Some(Next::Trim)
            }
            (Next::Sync, Some(Line::Failed(wire::Stage::Sync, errno))) => {
                trim.sync = Stage::Failed { errno };
                Some(Next::End)
            }
            (Next::Trim, Some(Line::TrimOk { bytes, ns })) => {
                trim.reported_bytes = Some(bytes);
                trim.trim = Stage::Ok { ns };
                Some(Next::End)
            }
            (Next::Trim, Some(Line::Failed(wire::Stage::Trim, errno))) => {
                trim.trim = Stage::Failed { errno };
                Some(Next::End)
            }
            _ => None,
        };
        match parsed {
            Some(state) => next = state,
            None => {
                trim.malformed = Some(line.to_owned());
                break;
            }
        }
    }
    trim
}

/// A target opened and checked: an ext4 directory, by its device and inode.
pub(crate) struct Target {
    pub path: PathBuf,
    pub dir: OwnedFd,
    pub dev: u64,
    pub ino: u64,
}

/// Open `path` as a directory and check it is on ext4.
pub(crate) fn open_target(path: &Path) -> Result<Target, String> {
    let dir = openat(
        None,
        path.as_os_str().as_bytes(),
        libc::O_RDONLY | libc::O_DIRECTORY,
    )
    .map_err(|e| {
        format!(
            "{}: {e} (a trim target is a directory)",
            crate::output::path(path)
        )
    })?;
    check_target(dir, path)
}

/// Open `name`, one component, inside the directory `parent` without
/// following a link, and check it is an ext4 directory; `path` is how it
/// is shown.
pub(crate) fn open_target_at(
    parent: &OwnedFd,
    name: impl AsRef<OsStr>,
    path: &Path,
) -> Result<Target, String> {
    let name = name.as_ref().as_bytes();
    if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') {
        return Err(format!("{} is not a child name", crate::output::path(path)));
    }
    let dir = openat(
        Some(parent),
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
    )
    .map_err(|e| format!("{}: {e}", crate::output::path(path)))?;
    check_target(dir, path)
}

fn check_target(dir: OwnedFd, path: &Path) -> Result<Target, String> {
    let st = stat_fd(&dir).map_err(|e| format!("{}: {e}", crate::output::path(path)))?;
    // SAFETY: a zeroed out-struct and a valid descriptor.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &raw mut sfs) } != 0 {
        return Err(format!("{}: {}", crate::output::path(path), last_error()));
    }
    // This also matches ext2 and ext3. The helper attempts FITRIM on the
    // actual mount after checking the same magic.
    if sfs.f_type != libc::EXT4_SUPER_MAGIC {
        return Err(format!(
            "{} is not on ext4 (filesystem magic 0x{:x}); brokkr trims ext4 only",
            crate::output::path(path),
            sfs.f_type
        ));
    }
    Ok(Target {
        path: path.to_path_buf(),
        dir,
        dev: st.st_dev,
        ino: st.st_ino,
    })
}

/// Trim the filesystem holding `dir` with the pinned `helper` under `hold`.
/// `Err` only when the helper could not be started; everything it did is
/// in the returned [`Trim`].
pub(crate) fn trim(
    console: &ConsoleSession,
    helper: &Helper,
    dir: &OwnedFd,
    hold: &crate::lockfile::LockGuard,
) -> Result<Trim, DevError> {
    let expected = stat_fd(dir)?.st_dev;
    let dir = duplicate_for_child(dir.as_fd())?;
    let lock = hold.duplicate_flock()?;
    let protocol = PROTOCOL.to_string();
    let ppid = std::process::id().to_string();
    let dir_fd = dir.as_raw_fd().to_string();
    let lock_fd = lock.as_raw_fd().to_string();
    let run = run_helper(
        console,
        helper,
        &[TRIM, &protocol, &ppid, &dir_fd, &lock_fd],
        &[dir.as_raw_fd(), lock.as_raw_fd()],
        // Filesystem writeback and discard have no fixed time budget.
        ChildLimit::None,
        Some(hold),
    );
    let run = match run {
        Ok(run) => run,
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Err(DevError::Interrupted),
        Err(e) => {
            return Err(DevError::Refused(format!(
                "{HELPER_PATH} could not start: {e}"
            )));
        }
    };
    let mut trim = parse(
        &String::from_utf8_lossy(&run.stdout),
        run.ending,
        run.output_cut || run.stdout_truncated,
        Some(expected),
    );
    trim.stderr = stderr_line(&run.stderr).map(str::to_owned);
    Ok(trim)
}

/// `brokkr fstrim [PATH...]`: every target validated before the first trim,
/// one trim per distinct filesystem, each reported.
pub(crate) fn cmd_fstrim(
    console: &ConsoleSession,
    paths: &[PathBuf],
    default: Option<PathBuf>,
) -> Result<(), DevError> {
    let paths: Vec<PathBuf> = if paths.is_empty() {
        vec![match default {
            Some(p) => p,
            None => std::env::current_dir()?,
        }]
    } else {
        paths.to_vec()
    };
    let mut targets: Vec<Target> = Vec::new();
    for path in &paths {
        let target = open_target(path).map_err(DevError::Refused)?;
        if targets.iter().all(|t| t.dev != target.dev) {
            targets.push(target);
        }
    }
    let helper = require_ready(console).map_err(DevError::Refused)?;
    let hold = crate::lockfile::require_hold(console, || {
        DevError::Internal("brokkr fstrim runs under the lock".to_owned())
    })?;
    let mut failed = 0_usize;
    for target in &targets {
        // A start error leaves no transcript. A reaped helper's failure
        // is a per-filesystem result, so the next target can still run.
        let result = trim(console, &helper, &target.dir, &hold)?;
        let line = format!(
            "{}: {}",
            crate::output::path(&target.path),
            result.describe()
        );
        if result.completed() {
            console.run_msg(&line);
        } else {
            failed += 1;
            console.error(&line);
        }
        if result.interrupted() {
            return Err(DevError::Interrupted);
        }
        if result.reap_unconfirmed() {
            return Err(DevError::Diagnostic(
                "brokkr could not confirm the helper exited, so no further trim starts; \
                 the lock stays held until it does"
                    .to_owned(),
            ));
        }
    }
    // Report each helper outcome before starting another trim. This final
    // count covers the whole command, whose status needs no extra diagnostic.
    if failed > 0 {
        console.error(&format!("{failed} trim(s) did not complete"));
        return Err(DevError::ExitCode(crate::error::EXIT_FAILURE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const HEAD: &str = "brokkr-fstrim 1\nlock held\ntarget 259:2 0123456789abcdef\n";

    fn run(body: &str, ending: Ending) -> Trim {
        parse(&format!("{HEAD}{body}"), ending, false, None)
    }

    const OK: &str = "sync ok 1\ntrim ok 1 1\n";

    #[test]
    fn probe_accepts_shipped_protocol_one_replies() {
        for (capability, code) in [
            ("cap_sys_admin effective", 0),
            ("cap_sys_admin absent", 1),
            ("cap_sys_admin unknown 38", 1),
        ] {
            let text = format!("brokkr-fstrim 1\n{capability}\n");
            let result = parse_probe(&text, &Ending::Exited(code), false);
            if code == 0 {
                assert!(matches!(result, Ok(Probe::Ready)));
            } else {
                assert!(
                    matches!(result, Ok(Probe::WithoutCapability(detail)) if detail == capability)
                );
            }
        }
    }

    #[test]
    fn probe_reports_a_version_mismatch_before_reading_the_other_protocol() {
        assert!(matches!(
            parse_probe(
                "brokkr-fstrim 2\na different reply\n",
                &Ending::Exited(0),
                false
            ),
            Ok(Probe::OtherProtocol(2))
        ));
    }

    #[test]
    fn probe_refuses_loose_versions_and_invalid_capability_results() {
        for (text, code) in [
            ("brokkr-fstrim  1\ncap_sys_admin effective\n", 0),
            ("brokkr-fstrim 1 \ncap_sys_admin effective\n", 0),
            ("brokkr-fstrim +1\ncap_sys_admin effective\n", 0),
            ("brokkr-fstrim 01\ncap_sys_admin effective\n", 0),
            ("brokkr-fstrim 1\ncap_sys_admin effective\n", 1),
            ("brokkr-fstrim 1\ncap_sys_admin absent\n", 0),
            ("brokkr-fstrim 1\ncap_sys_admin unexpected\n", 1),
            ("brokkr-fstrim 1\ncap_sys_admin unknown 2147483648\n", 1),
            ("brokkr-fstrim 1\ncap_sys_admin unknown \n", 1),
            ("brokkr-fstrim 1\ncap_sys_admin effective", 0),
        ] {
            assert!(
                parse_probe(text, &Ending::Exited(code), false).is_err(),
                "{text:?}"
            );
        }
        let valid = "brokkr-fstrim 1\ncap_sys_admin effective\n";
        assert!(parse_probe(valid, &Ending::Exited(0), true).is_err());
        assert!(parse_probe(valid, &Ending::Interrupted, false).is_err());
    }

    /// The target must be a device in form, match the one opened, and carry
    /// a sixteen-digit fsid.
    #[test]
    fn the_target_line_is_validated() {
        let head = |target: &str| format!("brokkr-fstrim 1\nlock held\ntarget {target}\n{OK}");
        let good = parse(
            &head("259:2 0123456789abcdef"),
            Ending::Exited(0),
            false,
            None,
        );
        assert!(good.completed());
        for target in [
            "bogus nope",
            "259:2 xyz",
            "259: 0123456789abcdef",
            "a:b 0123456789abcdef",
            "4294967296:2 0123456789abcdef",
            "2:4294967296 0123456789abcdef",
        ] {
            let t = parse(&head(target), Ending::Exited(0), false, None);
            assert!(t.malformed.is_some() && !t.completed(), "{target}");
        }
        let elsewhere = parse(
            &head("259:2 0123456789abcdef"),
            Ending::Exited(0),
            false,
            Some(libc::makedev(259, 3)),
        );
        assert!(!elsewhere.completed());
        let same = parse(
            &head("259:2 0123456789abcdef"),
            Ending::Exited(0),
            false,
            Some(libc::makedev(259, 2)),
        );
        assert!(same.completed());
    }

    #[test]
    fn target_opening_accepts_path_bytes_but_rejects_child_navigation() {
        let path = Path::new(std::ffi::OsStr::from_bytes(b"\xff\0"));
        // The NUL refuses before a filesystem lookup, even in a non-UTF-8 path.
        assert!(matches!(
            open_target(path),
            Err(why) if why.starts_with(r"\xff\u{0}:") && why.contains("NUL in path")
        ));
        let parent = openat(None, b".", libc::O_PATH | libc::O_DIRECTORY).unwrap();
        for name in ["", ".", "..", "sub/dir"] {
            assert!(matches!(
                open_target_at(&parent, name, Path::new(name)),
                Err(why) if why.ends_with("is not a child name")
            ));
        }
    }

    /// A partial line after a complete success is a cut capture.
    #[test]
    fn a_partial_tail_after_success_fails_completion() {
        let t = run(&format!("{OK}extra"), Ending::Exited(0));
        assert!(t.output_cut);
        assert!(!t.completed());
    }

    #[test]
    fn a_wait_failure_marks_the_reap_unconfirmed() {
        let t = run(
            OK,
            Ending::WaitFailed(crate::error::WaitFailure::Recorded("ECHILD".to_owned())),
        );
        assert!(t.reap_unconfirmed());
        assert!(!t.completed());
        let reset = t.to_reset(Path::new("/scratch"), None, None);
        assert_eq!(reset.ending, "wait failed: ECHILD");
        assert!(reset.reap_unconfirmed);
        let t = run(OK, Ending::StopMarker("wait failed".to_owned()));
        assert!(!t.reap_unconfirmed());
        assert!(!run(OK, Ending::Exited(0)).reap_unconfirmed());
    }

    #[test]
    fn a_full_run_parses_as_completed() {
        let t = run("sync ok 1500\ntrim ok 4096 2000000\n", Ending::Exited(0));
        assert_eq!(t.protocol, Some(1));
        assert!(t.lock_seen);
        assert_eq!(t.target.as_deref(), Some("259:2"));
        assert_eq!(t.fsid.as_deref(), Some("0123456789abcdef"));
        assert_eq!(t.sync, Stage::Ok { ns: 1500 });
        assert_eq!(t.trim, Stage::Ok { ns: 2_000_000 });
        assert_eq!(t.reported_bytes, Some(4096));
        assert!(t.completed(), "{t:?}");
    }

    #[test]
    fn old_reset_endings_still_read() {
        let reset = run(OK, Ending::Exited(0)).to_reset(Path::new("/scratch"), None, None);
        assert_eq!(reset.ending, "exit 0");
        let mut old = serde_json::to_value(reset).unwrap();
        old["target"] = serde_json::Value::from("4294967296:4294967296");
        for ending in [
            "exit 0",
            "exit 1",
            "interrupted",
            "signal 9",
            "not started",
            "wait failed: ECHILD",
        ] {
            old["ending"] = serde_json::Value::from(ending);
            old["completed"] = serde_json::Value::from(ending == "exit 0");
            let decoded: Reset = serde_json::from_value(old.clone()).unwrap();
            assert_eq!(decoded.ending, ending);
            assert_eq!(decoded.evidences_completion(), ending == "exit 0");
        }
    }

    #[test]
    fn clock_failure_is_diagnostic_without_crediting_an_untimed_stage() {
        let diagnostic = b"CLOCK_BOOTTIME after trim: Input/output error (os error 5)\n";
        let mut t = run("sync ok 10\n", Ending::Exited(1));
        t.stderr = stderr_line(diagnostic).map(str::to_owned);
        assert_eq!(t.sync, Stage::Ok { ns: 10 });
        assert_eq!(t.trim, Stage::Unreported);
        assert!(!t.completed());
        assert!(
            t.describe()
                .contains("trim unreported (exit 1: CLOCK_BOOTTIME after trim:")
        );
        let reset = t.to_reset(Path::new("/scratch"), None, None);
        assert_eq!(
            reset.ending,
            "exit 1: CLOCK_BOOTTIME after trim: Input/output error (os error 5)"
        );
        assert!(!reset.evidences_completion());
        let mut stopped = run("sync ok 10\n", Ending::Interrupted);
        stopped.stderr = t.stderr;
        assert_eq!(
            stopped.to_reset(Path::new("/scratch"), None, None).ending,
            "interrupted"
        );
    }

    #[test]
    fn stderr_diagnostics_are_short_complete_and_printable() {
        assert_eq!(stderr_line(b"first\nsecond\n"), Some("first"));
        assert_eq!(stderr_line(b"incomplete"), None);
        assert_eq!(stderr_line(b"\x1b[2Jignored\n"), None);
        assert_eq!(stderr_line(b"invalid \xff\n"), None);
        let mut long = vec![b'x'; 256];
        long.push(b'\n');
        assert_eq!(stderr_line(&long), None);
    }

    /// A stop after the sync keeps the sync and leaves the trim unreported.
    #[test]
    fn a_stopped_run_keeps_the_stages_it_finished() {
        let t = run("sync ok 10\n", Ending::Interrupted);
        assert_eq!(t.sync, Stage::Ok { ns: 10 });
        assert_eq!(t.trim, Stage::Unreported);
        assert!(!t.completed());
        assert!(t.describe().contains("trim unreported"), "{}", t.describe());
    }

    /// A last line without its newline was cut mid-write: not credited.
    #[test]
    fn an_unterminated_last_line_is_no_record() {
        let t = run("sync ok 10\ntrim ok 4096 20", Ending::Exited(0));
        assert_eq!(t.trim, Stage::Unreported);
        assert!(!t.completed());
    }

    #[test]
    fn failures_and_refusals_parse() {
        let t = run("sync ok 1\ntrim failed 1\n", Ending::Exited(1));
        assert_eq!(t.trim, Stage::Failed { errno: 1 });
        assert!(!t.completed());
        let t = parse(
            "brokkr-fstrim 1\nrefused fstype 0x58465342\n",
            Ending::Exited(2),
            false,
            None,
        );
        assert_eq!(t.refused.as_deref(), Some("fstype 0x58465342"));
        assert!(t.describe().starts_with("refused"));
    }

    /// Out of order, a success after a failure, a malformed errno, a line
    /// after the end, a skipped stage: each stops the reading there.
    #[test]
    fn a_transcript_out_of_order_or_form_is_never_completed() {
        let bad = [
            "trim ok 1 1\nsync ok 1\n",
            "sync failed 5\nsync ok 1\ntrim ok 1 1\n",
            "sync failed x\n",
            "sync ok 1\ntrim ok 1 1\ntrim ok 2 2\n",
            "sync ok 1\nrefused late\n",
        ];
        for body in bad {
            let t = run(body, Ending::Exited(0));
            assert!(!t.completed(), "{body:?}: {t:?}");
            assert!(t.malformed.is_some(), "{body:?}: {t:?}");
        }
        let skipped = parse(
            "brokkr-fstrim 1\nsync ok 1\ntrim ok 1 1\n",
            Ending::Exited(0),
            false,
            None,
        );
        assert!(!skipped.completed());
    }

    #[test]
    fn live_numbers_must_match_the_helper_spelling() {
        for line in [
            "sync ok +1",
            "sync ok 01",
            "sync failed +5",
            "sync failed 05",
        ] {
            let t = run(&format!("{line}\ntrim ok 1 1\n"), Ending::Exited(0));
            assert_eq!(t.malformed.as_deref(), Some(line));
            assert_eq!(t.sync, Stage::Unreported);
            assert_eq!(t.trim, Stage::Unreported);
        }
        for line in [
            "trim ok 0002 +3",
            "trim ok 2 +3",
            "trim ok 02 3",
            "trim failed 05",
        ] {
            let t = run(&format!("sync ok 0\n{line}\n"), Ending::Exited(0));
            assert_eq!(t.sync, Stage::Ok { ns: 0 });
            assert_eq!(t.trim, Stage::Unreported);
            assert_eq!(t.reported_bytes, None);
        }
        assert!(parse_dev("01:2").is_none());
        assert!(parse_dev("1:02").is_none());
    }

    /// Exit zero alone proves nothing: another protocol, a cut capture, or
    /// no trim line all fail completion.
    #[test]
    fn exit_zero_needs_the_whole_protocol() {
        assert!(!run("sync ok 1\n", Ending::Exited(0)).completed());
        let other = parse(
            "brokkr-fstrim 2\nlock held\ntarget 1:1 0123456789abcdef\nsync ok 1\ntrim ok 1 1\n",
            Ending::Exited(0),
            false,
            None,
        );
        assert!(other.malformed.is_none());
        assert_eq!(other.protocol, Some(2));
        assert_eq!(other.sync, Stage::Unreported);
        assert_eq!(other.trim, Stage::Unreported);
        assert!(!other.completed());
        let cut = parse(
            &format!("{HEAD}sync ok 1\ntrim ok 1 1\n"),
            Ending::Exited(0),
            true,
            None,
        );
        assert!(!cut.completed());
    }
}
