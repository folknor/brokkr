//! Cargo-family processes outside brokkr's protected trees.
//!
//! A fresh hold reaps Cargo jobs with a visible lock in its build directories.
//! The compile drain has a different scope: a compiler carrying a share of
//! the compile lease can block acquisition even if its project is elsewhere.
//! The operator can explicitly request a host-wide reap with `strays --kill`.
//! All three paths spare Cargo metadata readers and formatters and send
//! SIGKILL through pidfds.

use crate::output::ConsoleSession;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::{DevError, EXIT_FAILURE};
use crate::output;
pub(crate) use crate::process::ReaperExemptions;
use crate::process::{ProcIdentity, ProcStat, REAP_SAMPLE_LIMIT, ReapFailures};

brokkr_policy::declare! {
    pub(crate) STRAY_POLICIES in "src/stray.rs" {
        // Classification must reach a proven ancestry boundary. Expansion is a
        // separate best-effort policy: stop following a root after 64 edges while
        // retaining the independently classified roots deeper in the tree.
        const ANCESTRY_DEPTH_LIMIT: Count(usize) = 256;
        "Stray process ancestry cap";
        const DESCENDANT_DEPTH_LIMIT: Count(usize) = 64;
        "Stray process descendant depth cap";
        const STORE_WAIT: Seconds = 5;
        "Stray reap store gate wait";
        const STORE_POLL: Milliseconds = 20;
        "Stray reap store gate retry interval";
        const MAX_ARGV: Bytes(u64) = 64 * 1024;
        "Stray process command line read cap";
        const MAX_FDINFO_BYTES: Bytes(u64) = 8192;
        "Stray process fdinfo read cap";
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stray {
    pid: u32,
    identity: ProcIdentity,
    comm: String,
    depth: usize,
    started_by: String,
    starter: Option<String>,
}

/// A cheap prefilter and a label for attribution. Only the full executable
/// name and scope evidence can qualify a process for signalling.
fn is_cargo_family(comm: &str) -> bool {
    matches!(
        comm,
        "cargo"
            | "rustc"
            | "rustdoc"
            | "clippy-driver"
            | "brokkr-rustc-gu"
            | "build_script_bu"
            | "build-script-bu"
            | "brokkr-rustc-guard"
            | brokkr_build_plan::FRONT_END
    ) || comm.starts_with("cargo-")
        || comm.starts_with("brokkr-cargo-")
}

fn is_cargo_executable(name: &str) -> bool {
    matches!(
        name,
        "cargo"
            | "cargo-clippy"
            | "cargo-miri"
            | "cargo-nextest"
            | "rustc"
            | "rustdoc"
            | "clippy-driver"
            | "brokkr-rustc-guard"
            | brokkr_build_plan::FRONT_END
    ) || brokkr_build_plan::compatibility_name(name)
        || is_build_script(name)
}

fn is_build_script(name: &str) -> bool {
    matches!(name, "build-script-build" | "build_script_build")
        || name
            .strip_prefix("build_script_build-")
            .is_some_and(|hash| {
                hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
}

/// The current holder's local PID or its separate PID namespace. The shared
/// process-tree rule also protects our own invocation.
#[derive(Debug, PartialEq, Eq)]
struct Ownership {
    acquisition: Option<brokkr_lock::AcqId>,
    me: u32,
    holder: Option<u32>,
    foreign_ns: Option<u64>,
}

impl Ownership {
    fn exemptions(&self, table: &HashMap<u32, ProcEntry>) -> ReaperExemptions {
        ReaperExemptions::from_parent_pairs(
            self.me,
            table.iter().map(|(&pid, entry)| (pid, entry.ppid)),
        )
    }

    fn owns(&self, pid: u32, exemptions: &ReaperExemptions) -> bool {
        exemptions.contains(pid)
            || self.holder == Some(pid)
            || self.foreign_ns.is_some_and(|ns| within_ns(pid, ns))
    }
}

/// Unknown membership is protected. NS_GET_PARENT can return EPERM before
/// reaching our namespace, so only reaching our own inode proves exclusion.
fn within_ns(pid: u32, ns: u64) -> bool {
    const NS_GET_PARENT: libc::c_ulong = 0xb702;
    let Some(own) = crate::process::namespace_inode("/proc/self/ns/pid") else {
        return true;
    };
    let Ok(file) = fs::File::open(format!("/proc/{pid}/ns/pid")) else {
        return true;
    };
    let mut current: OwnedFd = file.into();
    for _ in 0..33 {
        // SAFETY: fstat on an owned descriptor into a writable stat buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(current.as_raw_fd(), &mut st) } != 0 {
            return true;
        }
        if st.st_ino == ns {
            return true;
        }
        if st.st_ino == own.get() {
            return false;
        }
        // SAFETY: a successful ioctl returns a newly owned file descriptor.
        let parent = unsafe { libc::ioctl(current.as_raw_fd(), NS_GET_PARENT) };
        if parent < 0 {
            return true;
        }
        current = unsafe { OwnedFd::from_raw_fd(parent) };
    }
    true
}

#[derive(Debug)]
enum ScanRefusal {
    ProcNamespace,
    Proc(io::Error),
    UnknownHolder,
    Store(PathBuf, io::Error),
}

impl From<ScanRefusal> for DevError {
    fn from(error: ScanRefusal) -> Self {
        let message = match error {
            ScanRefusal::Store(root, error) => {
                format!("cannot check build store {} ({error})", output::path(&root))
            }
            ScanRefusal::ProcNamespace => "cannot verify the local PID namespace".to_owned(),
            ScanRefusal::Proc(error) => format!("cannot scan processes ({error})"),
            ScanRefusal::UnknownHolder => "cannot verify the brokkr lock holder".to_owned(),
        };
        Self::Refused(format!("strays: {message}"))
    }
}

fn current_ownership(table: &HashMap<u32, ProcEntry>) -> Result<Ownership, ScanRefusal> {
    let mut ownership = Ownership {
        acquisition: None,
        me: std::process::id(),
        holder: None,
        foreign_ns: None,
    };
    let Some(info) = crate::lockfile::status().map_err(|_| ScanRefusal::UnknownHolder)? else {
        return Ok(ownership);
    };
    let identity = info.process_identity().ok_or(ScanRefusal::UnknownHolder)?;
    let boot = info
        .identity
        .host
        .boot
        .clone()
        .ok_or(ScanRefusal::UnknownHolder)?;
    if crate::process::local_boot_id().as_ref() != Some(&boot) {
        return Err(ScanRefusal::UnknownHolder);
    }
    if let Some(ns) = info.identity.host.foreign_pid_namespace() {
        // The holder's namespace must be visible below ours. An enclosing
        // namespace is also foreign, but reaching our own inode would not
        // prove that a process was outside that holder's namespace.
        if !table
            .keys()
            .any(|pid| crate::process::namespace_inode(&format!("/proc/{pid}/ns/pid")) == Some(ns))
        {
            return Err(ScanRefusal::UnknownHolder);
        }
        ownership.foreign_ns = Some(ns.get());
    } else if info.identity.host.shares_namespace() && crate::process::identity_matches(identity) {
        ownership.holder = Some(identity.pid().get());
    } else {
        return Err(ScanRefusal::UnknownHolder);
    }
    ownership.acquisition = info.acq_id;
    Ok(ownership)
}

// Mark even non-Cargo carriers. Both ancestry classification and descendant
// expansion stop at a protected tree, including children that cleared env.
fn protect_launches(table: &mut HashMap<u32, ProcEntry>, owner: &Ownership, scope: ReapScope<'_>) {
    mark_launches(
        table,
        owner,
        scope,
        crate::lockfile::collector::carries_acquisition,
    );
}

fn mark_launches(
    table: &mut HashMap<u32, ProcEntry>,
    owner: &Ownership,
    scope: ReapScope<'_>,
    carries: impl Fn(u32, &str) -> bool,
) {
    let Some(acq) = &owner.acquisition else {
        return;
    };
    for (&pid, row) in table.iter_mut().take_while(|_| scope.active()) {
        if carries(pid, acq.as_str()) {
            row.protection = Protection::Tree;
        }
    }
}

struct ProcEntry {
    ppid: u32,
    comm: String,
    identity: ProcIdentity,
    protection: Protection,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Protection {
    None,
    Process,
    Tree,
}

/// The first positional argument after Cargo's global options. When the
/// option syntax is unfamiliar, the command is exempt from destructive scans.
fn cargo_subcommand(argv: &[u8]) -> Option<&[u8]> {
    let mut args = argv.split(|&byte| byte == 0).skip(1).peekable();
    if args.peek().is_some_and(|arg| arg.starts_with(b"+")) {
        args.next();
    }
    while let Some(arg) = args.next() {
        match arg {
            b"" => return None,
            b"--config" | b"--color" | b"-C" | b"-Z" => {
                args.next().filter(|value| !value.is_empty())?;
            }
            b"--verbose" | b"--quiet" | b"--frozen" | b"--locked" | b"--offline" => {}
            arg if arg.starts_with(b"--config=") || arg.starts_with(b"--color=") => {}
            arg if arg.starts_with(b"-") => {
                let cluster = arg.strip_prefix(b"-")?;
                if cluster.is_empty() {
                    return None;
                }
                let mut flags = cluster
                    .iter()
                    .copied()
                    .skip_while(|&flag| matches!(flag, b'v' | b'q'));
                match flags.next() {
                    None => {}
                    Some(b'C' | b'Z') if flags.next().is_none() => {
                        args.next().filter(|value| !value.is_empty())?;
                    }
                    Some(b'C' | b'Z') => {}
                    _ => return None,
                }
            }
            command => return Some(command),
        }
    }
    None
}

fn protection(pid: u32, comm: &str) -> Protection {
    if comm.starts_with("rust-analyzer") {
        return Protection::Process;
    }
    if matches!(comm, "cargo-fmt" | "rustfmt") {
        return Protection::Tree;
    }
    if comm == "brokkr" {
        // The same executable may be running lock-free beneath a stray.
        // Protect that process by inode, leaving its Cargo children to their
        // own classification and scope checks.
        let own = FileId::from_path(Path::new("/proc/self/exe"));
        let other = FileId::from_path(Path::new(&format!("/proc/{pid}/exe")));
        if own.is_some() && own == other {
            return Protection::Process;
        }
    }
    if comm != "cargo" {
        return Protection::None;
    }
    // Read only a bounded argv. A truncated or unreadable argv cannot prove
    // that this is a build. Metadata includes the lock-free brokkr queries.
    let Ok(file) = fs::File::open(format!("/proc/{pid}/cmdline")) else {
        return Protection::Tree;
    };
    let mut argv = Vec::new();
    if file.take(MAX_ARGV + 1).read_to_end(&mut argv).is_err() || argv.len() as u64 > MAX_ARGV {
        return Protection::Tree;
    }
    if matches!(cargo_subcommand(&argv), None | Some(b"fmt" | b"metadata")) {
        Protection::Tree
    } else {
        Protection::None
    }
}

fn read_proc(
    scope: ReapScope<'_>,
    report_incomplete: impl FnOnce(&str),
) -> Result<HashMap<u32, ProcEntry>, ScanRefusal> {
    if !crate::process::procfs_is_own_namespace() {
        return Err(ScanRefusal::ProcNamespace);
    }
    let snapshot =
        crate::process::ProcTable::snapshot_while(|| scope.active()).map_err(ScanRefusal::Proc)?;
    // Report gaps while retaining verified candidates. An unrelated unreadable
    // row cannot prevent recovery from a visible blocker. A root still needs
    // a complete ancestry chain, a fresh identity and, for automatic reaps,
    // current blocking evidence. Even an error-free scan is only a census of
    // visible processes and can miss a fork or reparenting during the scan.
    if let Some(reason) = snapshot.incomplete() {
        report_incomplete(reason);
    }
    let table: HashMap<_, _> = snapshot
        .iter()
        .take_while(|_| scope.active())
        .map(|(&pid, stat)| {
            (
                pid.get(),
                ProcEntry {
                    ppid: stat.parent().map_or(0, crate::process::Pid::get),
                    comm: stat.comm().to_owned(),
                    identity: stat.identity(),
                    protection: protection(pid.get(), stat.comm()),
                },
            )
        })
        .collect();
    scope.check()?;
    let mut cursor = table.get(&std::process::id());
    for _ in 0..=ANCESTRY_DEPTH_LIMIT {
        let Some(entry) = cursor else { break };
        if entry.ppid == 0 {
            return Ok(table);
        }
        cursor = parent_of(&table, entry);
    }
    Err(ScanRefusal::Proc(io::Error::other(
        "the reaper's own parent chain is incomplete",
    )))
}

fn parent_of<'a>(table: &'a HashMap<u32, ProcEntry>, child: &ProcEntry) -> Option<&'a ProcEntry> {
    table
        .get(&child.ppid)
        .filter(|parent| parent.identity.could_have_forked(child.identity))
}

/// Find visible cargo-family candidates, leaves first. Stop when the ancestry
/// is protected or cannot be verified from this snapshot.
fn classify(
    table: &HashMap<u32, ProcEntry>,
    ownership: &Ownership,
    scope: ReapScope<'_>,
) -> Vec<Stray> {
    let exemptions = ownership.exemptions(table);
    let mut strays = Vec::new();
    for (&pid, entry) in table.iter().take_while(|_| scope.active()) {
        if !is_cargo_family(&entry.comm)
            || entry.protection != Protection::None
            || ownership.owns(pid, &exemptions)
        {
            continue;
        }
        let mut starter = None;
        let mut depth = 0;
        let mut cursor = entry;
        while cursor.ppid != 0 && depth < ANCESTRY_DEPTH_LIMIT {
            if ownership.holder == Some(cursor.ppid) {
                break;
            }
            let Some(parent) = parent_of(table, cursor) else {
                break;
            };
            if parent.protection == Protection::Tree {
                break;
            }
            if starter.is_none() && !is_cargo_family(&parent.comm) {
                starter = Some((cursor.ppid, parent.comm.clone()));
            }
            depth += 1;
            cursor = parent;
        }
        if cursor.ppid != 0 {
            continue;
        }
        let started_by = starter.as_ref().map_or_else(
            || "unknown".to_owned(),
            |(pid, comm)| format!("{comm} (pid {pid})"),
        );
        strays.push(Stray {
            pid,
            identity: entry.identity,
            comm: entry.comm.clone(),
            depth,
            started_by,
            starter: starter.map(|(_, comm)| comm),
        });
    }
    strays.sort_by(|a, b| b.depth.cmp(&a.depth).then(a.pid.cmp(&b.pid)));
    strays
}

/// The granted flock identifies the lock file by device and inode. The path
/// is used to put Cargo locks in scope, never as a substitute for the grant.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: libc::dev_t,
    inode: u64,
}

impl FileId {
    fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        meta.is_file().then_some(Self {
            dev: meta.dev(),
            inode: meta.ino(),
        })
    }

    fn from_lock(location: &str) -> Option<Self> {
        let (dev, inode) = crate::process::inflight::lock_location(location)?;
        Some(Self { dev, inode })
    }
}

#[derive(Clone, Copy)]
enum ReapScope<'a> {
    Host,
    TargetDirs(&'a [PathBuf], &'a fs::Metadata),
    CompileLease { file: FileId, deadline: Instant },
}

impl ReapScope<'_> {
    fn active(self) -> bool {
        match self {
            Self::CompileLease { deadline, .. } => {
                Instant::now() < deadline && !crate::shutdown::should_unwind()
            }
            _ => true,
        }
    }

    fn check(self) -> Result<(), ScanRefusal> {
        if self.active() {
            Ok(())
        } else {
            Err(ScanRefusal::Proc(io::Error::new(
                io::ErrorKind::Interrupted,
                "the compile drain stopped the stray reap",
            )))
        }
    }

    fn includes(self, stray: &Stray) -> Result<bool, ScanRefusal> {
        let proc = PathBuf::from(format!("/proc/{}", stray.pid));
        if !same_user(&proc) {
            return Ok(false);
        }
        let Ok(exe) = fs::read_link(proc.join("exe")) else {
            return Ok(false);
        };
        let Some(name) = exe.file_name().and_then(|name| name.to_str()) else {
            return Ok(false);
        };
        let name = name.strip_suffix(" (deleted)").unwrap_or(name);
        if !is_cargo_executable(name) {
            return Ok(false);
        }
        match self {
            Self::Host => Ok(true),
            Self::TargetDirs(dirs, lock) => {
                if is_build_script(name) {
                    // The same spelling can refer to different files across
                    // mount namespaces. Verify the inode in our target tree.
                    return Ok(FileId::from_path(&exe)
                        .is_some_and(|id| FileId::from_path(&proc.join("exe")) == Some(id))
                        && in_destination(dirs, lock, &exe)?);
                }
                has_scoped_lock(&proc, self, name)
            }
            Self::CompileLease { .. } => has_scoped_lock(&proc, self, name),
        }
    }
}

/// A live target contains a namespace of independent Cargo destinations.
fn in_build_dirs(dirs: &[PathBuf], path: &Path) -> bool {
    dirs.iter().any(|dir| {
        path.strip_prefix(dir)
            .is_ok_and(|relative| !relative.starts_with(crate::target_namespace::WORKTREES))
    })
}

fn in_destination(dirs: &[PathBuf], lock: &fs::Metadata, path: &Path) -> Result<bool, ScanRefusal> {
    if !in_build_dirs(dirs, path) {
        return Ok(false);
    }
    // Check the candidate's own store on both passes. A snapshot taken
    // before reading procfs could miss a newly started build. A nested
    // target can have orphans even while the outer store is busy.
    let Some(root) = path
        .ancestors()
        .find(|ancestor| ancestor.ends_with(brokkr_build_store::CONTAINER))
    else {
        return Ok(true);
    };
    let deadline = Instant::now() + STORE_WAIT;
    brokkr_build_store::may_reap(root, lock, || {
        if Instant::now() >= deadline || crate::shutdown::should_unwind() {
            return false;
        }
        std::thread::sleep(STORE_POLL);
        true
    })
    .map_err(|error| ScanRefusal::Store(root.to_owned(), error))
}

fn same_user(proc: &Path) -> bool {
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    fs::metadata(proc).is_ok_and(|meta| meta.uid() == uid)
}

/// Before Cargo locks a profile (and between phases), only the front
/// end itself can qualify by the shared flock on its request directory.
fn holds_attempt(proc: &Path, dir: &Path, id: FileId) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(meta) = dir.symlink_metadata() else {
        return false;
    };
    if !meta.is_dir() || meta.dev() != id.dev || meta.ino() != id.inode {
        return false;
    }
    let Some(program) = crate::front::program()
        .ok()
        .and_then(|path| FileId::from_path(&path))
    else {
        return false;
    };
    if FileId::from_path(&proc.join("exe")) != Some(program) {
        return false;
    }
    let Some(request) = brokkr_build_store::orphan_request(dir) else {
        return false;
    };
    let mut argv = Vec::new();
    if fs::File::open(proc.join("cmdline"))
        .and_then(|file| file.take(MAX_ARGV + 1).read_to_end(&mut argv))
        .is_err()
        || argv.len() as u64 > MAX_ARGV
    {
        return false;
    }
    let mut args = argv.split(|byte| *byte == 0).skip(1);
    args.next() == Some(request.as_os_str().as_bytes())
        && args.next() == Some(&[][..])
        && args.next().is_none()
}

/// Check the process's own fdinfo, which also names flock grants inherited
/// from an exited parent. /proc/locks' original owner PID can be stale.
fn has_scoped_lock(
    proc: &Path,
    scope: ReapScope<'_>,
    executable: &str,
) -> Result<bool, ScanRefusal> {
    let Ok(entries) = fs::read_dir(proc.join("fdinfo")) else {
        return Ok(false);
    };
    for entry in entries.take_while(|_| scope.active()).flatten() {
        let Ok(file) = fs::File::open(entry.path()) else {
            continue;
        };
        // The lock rows precede fd-specific output (which can be large for
        // epoll and inotify). Ignore a partial row at the end of the read.
        let mut info = String::new();
        if file
            .take(MAX_FDINFO_BYTES)
            .read_to_string(&mut info)
            .is_err()
        {
            continue;
        }
        for (mode, id) in fdinfo_flocks(&info) {
            if match scope {
                ReapScope::CompileLease { file, .. } => mode == "READ" && id == file,
                ReapScope::TargetDirs(dirs, lock) => {
                    let Ok(path) = fs::read_link(proc.join("fd").join(entry.file_name())) else {
                        continue;
                    };
                    let name = path.file_name().and_then(|name| name.to_str());
                    let cargo = matches!(
                        name,
                        Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
                    ) && FileId::from_path(&path) == Some(id);
                    let attempt = (executable == brokkr_build_plan::FRONT_END
                        || brokkr_build_plan::compatibility_name(executable))
                        && mode == "READ"
                        && in_build_dirs(dirs, &path)
                        && holds_attempt(proc, &path, id);
                    (cargo || attempt) && in_destination(dirs, lock, &path)?
                }
                ReapScope::Host => false,
            } {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn fdinfo_flocks(info: &str) -> impl Iterator<Item = (&str, FileId)> {
    info.split_inclusive('\n').filter_map(|line| {
        let line = line.strip_suffix('\n')?.strip_prefix("lock:")?;
        let mut fields = line.split_whitespace();
        let kind = fields.nth(1)?; // After the kernel row number.
        let advisory = fields.next()?;
        let mode = fields.next()?;
        if kind != "FLOCK" || advisory != "ADVISORY" || !matches!(mode, "READ" | "WRITE") {
            return None;
        }
        Some((mode, FileId::from_lock(fields.nth(1)?)?))
    })
}

fn find(
    scope: ReapScope<'_>,
    report_incomplete: impl FnOnce(&str),
) -> Result<Vec<Stray>, ScanRefusal> {
    let mut table = read_proc(scope, report_incomplete)?;
    let ownership = current_ownership(&table)?;
    protect_launches(&mut table, &ownership, scope);
    scope.check()?;
    let mut strays = Vec::new();
    for stray in classify(&table, &ownership, scope) {
        scope.check()?;
        if scope.includes(&stray)? && crate::process::identity_matches(stray.identity) {
            strays.push(stray);
        }
    }
    scope.check()?;
    Ok(strays)
}

/// Descendant edges come from the refreshed table. `linked` confirms each one
/// after the census ([`crate::process::is_child_of`]), since a reused parent
/// PID can index another process's children.
fn collect_descendants(
    table: &HashMap<u32, ProcEntry>,
    roots: &[(usize, ProcIdentity)],
    ownership: &Ownership,
    scope: ReapScope<'_>,
    linked: impl Fn(ProcIdentity, ProcIdentity) -> bool,
) -> Vec<(usize, ProcIdentity)> {
    let exemptions = ownership.exemptions(table);
    let mut children: HashMap<u32, Vec<&ProcEntry>> = HashMap::new();
    for entry in table.values().take_while(|_| scope.active()) {
        children.entry(entry.ppid).or_default().push(entry);
    }
    let mut seen: HashSet<_> = roots
        .iter()
        .map(|(_, identity)| identity.pid().get())
        .collect();
    let mut pending: Vec<_> = roots
        .iter()
        .map(|&(depth, identity)| (depth, 0, identity))
        .collect();
    let mut out = Vec::new();
    while scope.active()
        && let Some((depth, distance, parent)) = pending.pop()
    {
        let Some(kids) = children.get(&parent.pid().get()) else {
            continue;
        };
        if distance == DESCENDANT_DEPTH_LIMIT || ownership.owns(parent.pid().get(), &exemptions) {
            continue;
        }
        for child in kids.iter().take_while(|_| scope.active()) {
            let pid = child.identity.pid().get();
            if child.protection != Protection::None
                || !parent.could_have_forked(child.identity)
                || ownership.owns(pid, &exemptions)
                || seen.contains(&pid)
                || !linked(parent, child.identity)
                || !seen.insert(pid)
            {
                continue;
            }
            out.push((depth + 1, child.identity));
            pending.push((depth + 1, distance + 1, child.identity));
        }
    }
    out
}

#[derive(Default)]
struct ReapReport<'a> {
    roots_signalled: usize,
    strays_signalled: Vec<&'a Stray>,
    descendants_signalled: usize,
    gone: usize,
    failures: ReapFailures,
}

impl ReapReport<'_> {
    fn sent(&self) -> usize {
        self.roots_signalled + self.descendants_signalled
    }
}

fn kill<'a>(
    strays: &'a [Stray],
    scope: ReapScope<'_>,
    report_incomplete: impl FnOnce(&str),
) -> Result<ReapReport<'a>, ScanRefusal> {
    // Selection and delivery use different points in time. The manual list
    // may take time to print, and an automatic root may have entered a
    // protected tree or stopped blocking the hold while we checked its fds.
    let mut table = read_proc(scope, report_incomplete)?;
    let ownership = current_ownership(&table)?;
    protect_launches(&mut table, &ownership, scope);
    scope.check()?;
    let fresh: HashMap<_, _> = classify(&table, &ownership, scope)
        .into_iter()
        .map(|stray| (stray.identity, stray))
        .collect();
    let mut report = ReapReport::default();
    let mut targets = Vec::new();
    for stray in strays {
        scope.check()?;
        if let Some(now) = fresh.get(&stray.identity)
            && now.comm == stray.comm
            && scope.includes(now)?
            && crate::process::identity_matches(now.identity)
        {
            targets.push((now.depth, now.identity, Some(stray)));
        } else if crate::process::generation(stray.identity) == crate::process::Generation::Gone {
            report.gone += 1;
        } else {
            report
                .failures
                .record(|| format!("PID {} no longer qualifies for the reap", stray.pid));
        }
    }
    if targets.is_empty() {
        return Ok(report);
    }
    let roots: Vec<_> = targets
        .iter()
        .map(|&(depth, identity, _)| (depth, identity))
        .collect();
    let descendants = collect_descendants(&table, &roots, &ownership, scope, |parent, child| {
        crate::process::is_child_of(parent, child).unwrap_or(false)
    });
    targets.extend(
        descendants
            .into_iter()
            .map(|(depth, identity)| (depth, identity, None)),
    );
    targets.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.pid().cmp(&b.1.pid())));
    // The manual scan can race a lock handoff. Recheck after the slow procfs
    // work. An atomic handoff between lock acquisition and arbitrary signals
    // would need a protocol shared with acquirers.
    scope.check()?;
    if current_ownership(&table)? != ownership {
        return Err(ScanRefusal::UnknownHolder);
    }
    for (_, identity, stray) in targets.into_iter().take_while(|_| scope.active()) {
        match signal(identity, stray.map(|s| s.comm.as_str()), scope, &ownership) {
            SignalResult::Sent => {
                if let Some(stray) = stray {
                    report.roots_signalled += 1;
                    if report.strays_signalled.len() < REAP_SAMPLE_LIMIT {
                        report.strays_signalled.push(stray);
                    }
                } else {
                    report.descendants_signalled += 1;
                }
            }
            SignalResult::Gone => report.gone += 1,
            SignalResult::Unsent(reason) => report
                .failures
                .record(|| format!("PID {}: {reason}", identity.pid().get())),
        }
    }
    Ok(report)
}

enum SignalResult {
    Sent,
    Gone,
    Unsent(String),
}

fn signal(
    identity: ProcIdentity,
    expected_comm: Option<&str>,
    scope: ReapScope<'_>,
    ownership: &Ownership,
) -> SignalResult {
    let pid = identity.pid();
    let reason = match ProcStat::read(pid) {
        Ok(stat) => {
            if stat.identity() != identity {
                return SignalResult::Gone;
            }
            if expected_comm.is_some_and(|comm| comm != stat.comm())
                || ownership.acquisition.as_ref().is_some_and(|acq| {
                    crate::lockfile::collector::carries_acquisition(pid.get(), acq.as_str())
                })
                || protection(pid.get(), stat.comm()) != Protection::None
                || !same_user(Path::new(&format!("/proc/{}", pid.get())))
            {
                return SignalResult::Unsent(
                    "process name, ownership or protection changed".into(),
                );
            }
            if !scope.active() {
                return SignalResult::Unsent("the compile drain stopped the stray reap".into());
            }
            match crate::process::kill_verified(identity, libc::SIGKILL) {
                Ok(crate::process::Delivery::Signalled) => return SignalResult::Sent,
                Ok(crate::process::Delivery::Exited) => return SignalResult::Gone,
                Ok(crate::process::Delivery::Unverified) => {
                    "could not verify process identity".into()
                }
                Err(error) => error.to_string(),
            }
        }
        Err(error) => error.to_string(),
    };
    if crate::process::generation(identity) == crate::process::Generation::Gone {
        SignalResult::Gone
    } else {
        SignalResult::Unsent(reason)
    }
}

fn reap_line(report: &ReapReport<'_>) -> String {
    let mut comms = Vec::<(&str, usize)>::new();
    let mut by = Vec::<&str>::new();
    for stray in &report.strays_signalled {
        match comms.iter_mut().find(|(comm, _)| *comm == stray.comm) {
            Some((_, n)) => *n += 1,
            None => comms.push((&stray.comm, 1)),
        }
        let name = stray.starter.as_deref().unwrap_or("unknown");
        if !by.contains(&name) {
            by.push(name);
        }
    }
    let mut line = format!(
        "SIGKILL sent to {}",
        output::count(report.roots_signalled, "stray cargo process")
    );
    if !comms.is_empty() {
        let mut comms = comms
            .into_iter()
            .map(|(comm, n)| {
                let comm = crate::lockfile::observe::sanitize(comm);
                if n > 1 { format!("{comm} x{n}") } else { comm }
            })
            .collect::<Vec<_>>();
        let omitted = report.roots_signalled - report.strays_signalled.len();
        if omitted > 0 {
            comms.push(format!("{omitted} more"));
        }
        line.push_str(&format!(
            " ({}) started by {}",
            comms.join(", "),
            crate::lockfile::observe::sanitize(&by.join(", "))
        ));
    }
    if report.descendants_signalled > 0 {
        line.push_str(&format!(
            " and {}",
            output::count(report.descendants_signalled, "descendant")
        ));
    }
    if report.gone > 0 {
        line.push_str(&format!(", {} already gone", report.gone));
    }
    if report.failures.count() > 0 {
        line.push_str(&format!(
            ", {} could not be signalled ({})",
            report.failures.count(),
            report.failures
        ));
    }
    line
}

fn reap_automatically(console: &ConsoleSession, scope: ReapScope<'_>) -> Result<bool, DevError> {
    match try_reap(console, scope) {
        Ok(sent) => Ok(sent),
        Err(error @ ScanRefusal::Store(..)) => Err(error.into()),
        Err(error) => {
            console.detail(&DevError::from(error).to_string());
            Ok(false)
        }
    }
}

fn try_reap(console: &ConsoleSession, scope: ReapScope<'_>) -> Result<bool, ScanRefusal> {
    let log_incomplete = |reason: &str| {
        console.detail(&format!("stray process scan incomplete: {reason}"));
    };
    let strays = find(scope, log_incomplete)?;
    if strays.is_empty() {
        return Ok(false);
    }
    let report = kill(&strays, scope, log_incomplete)?;
    if report.sent() > 0 {
        console.strays_msg(&reap_line(&report));
    } else if report.failures.count() > 0 {
        console.detail(&reap_line(&report));
    }
    Ok(report.sent() > 0)
}

/// Resolve slots through the same placement check as the build. Never
/// infer a live destination from a failed slot verification.
pub(crate) fn reap_after_lock(
    console: &ConsoleSession,
    root: &Path,
    hold: &crate::lockfile::LockGuard,
) -> Result<(), DevError> {
    #[cfg(test)]
    if crate::test_scratch::cargo_fixture_target(root).is_some() {
        return Ok(());
    }
    match build_dirs(console, root) {
        Ok(dirs) if !dirs.is_empty() => {
            reap_automatically(
                console,
                ReapScope::TargetDirs(&dirs, &hold.lock_metadata()?),
            )?;
        }
        Ok(_) => {}
        Err(error) => console.detail(&format!("skipping stray reap: {error}")),
    }
    Ok(())
}

fn build_dirs(console: &ConsoleSession, root: &Path) -> Result<Vec<PathBuf>, DevError> {
    let paths = match crate::worktree::isolated_target_dir(console, root)? {
        Some(target) => vec![target],
        None => live_dirs(root),
    };
    for path in &paths {
        crate::build_store::check_path(path)?;
    }
    Ok(paths
        .into_iter()
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .filter(|dir| dir.is_dir())
        .collect())
}

// Starting Cargo here to discover live config could itself wait on the lock.
fn live_dirs(root: &Path) -> Vec<PathBuf> {
    let env_path = |key| {
        crate::startup::var_os(key)
            .filter(|dir| !dir.is_empty())
            .map(|dir| root.join(dir))
    };
    let target = env_path("CARGO_TARGET_DIR")
        .or_else(|| env_path("CARGO_BUILD_TARGET_DIR"))
        .unwrap_or_else(|| root.join("target"));
    std::iter::once(target)
        .chain(env_path("CARGO_BUILD_BUILD_DIR"))
        .collect()
}

/// Try to clear earlier compilers with a visible share of the lease flock.
/// The exclusive flock in acquisition is still the proof that it drained.
pub fn reap_for_drain(console: &ConsoleSession, lease: std::os::fd::RawFd, deadline: Instant) {
    let signalled =
        FileId::from_path(Path::new(&format!("/proc/self/fd/{lease}"))).is_some_and(|file| {
            reap_automatically(console, ReapScope::CompileLease { file, deadline }).unwrap_or(false)
        });
    if !signalled && Instant::now() < deadline && !crate::shutdown::should_unwind() {
        console.lock_msg("stray reap sent no signals to visible compile lease holders");
    }
}

/// Bare `brokkr strays` lists the same candidates `--kill` can explicitly reap.
pub fn cmd_strays(console: &ConsoleSession, kill_them: bool) -> Result<(), DevError> {
    let mut incomplete = false;
    let mut warn_incomplete = |reason: &str| {
        if !std::mem::replace(&mut incomplete, true) {
            console.warn(&format!("stray process scan incomplete: {reason}"));
        }
    };
    let strays = find(ReapScope::Host, &mut warn_incomplete)?;
    if strays.is_empty() {
        if !incomplete {
            console.strays_msg("no stray cargo processes");
        }
        return Ok(());
    }
    for s in &strays {
        console.strays_msg(&format!(
            "{} (pid {}) started by {}",
            crate::lockfile::observe::sanitize(&s.comm),
            s.pid,
            crate::lockfile::observe::sanitize(&s.started_by)
        ));
    }
    if kill_them {
        let report = kill(&strays, ReapScope::Host, &mut warn_incomplete)?;
        console.strays_msg(&reap_line(&report));
        if report.failures.count() > 0 {
            return Err(DevError::ExitCode(EXIT_FAILURE));
        }
    } else {
        console.strays_msg(
            "`brokkr strays --kill` sends SIGKILL to eligible strays across the host (`brokkr man hygiene strays`)",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> HashMap<u32, ProcEntry> {
        rows.iter()
            .map(|&(pid, ppid, comm)| {
                (
                    pid,
                    ProcEntry {
                        ppid,
                        comm: comm.to_owned(),
                        identity: crate::process::ProcIdentity::new(
                            crate::process::Pid::new(pid).unwrap(),
                            crate::process::StartTicks::new(u64::from(pid) * 100),
                        ),
                        protection: match comm {
                            "cargo-fmt" | "rustfmt" => Protection::Tree,
                            "rust-analyzer" => Protection::Process,
                            _ => Protection::None,
                        },
                    },
                )
            })
            .collect()
    }

    /// No hold, and nothing of ours in the tree.
    /// A process is within its own PID namespace, and the parent walk stops at
    /// this process's namespace with "not within" for any other inode.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn namespace_containment_walks_to_our_own_namespace() {
        let me = std::process::id();
        let own = crate::process::namespace_inode("/proc/self/ns/pid")
            .unwrap()
            .get();
        assert!(within_ns(me, own));
        assert!(!within_ns(me, own.wrapping_add(1)));
        let o = Ownership {
            acquisition: None,
            me: 1,
            holder: None,
            foreign_ns: Some(own),
        };
        let exemptions = ReaperExemptions::from_parent_pairs(me, std::iter::empty());
        assert!(o.owns(me, &exemptions));
    }

    fn foreign() -> Ownership {
        Ownership {
            acquisition: None,
            me: 999_999,
            holder: None,
            foreign_ns: None,
        }
    }

    #[test]
    fn starting_inside_a_pinned_tree_selects_only_its_verified_destination() {
        // The fixture supplies the same pinned placement as a verified slot.
        // Inspect placement directly, without running the host reaper.
        let root = crate::test_scratch::cargo_fixture("stray_pinned");
        let target = root.join("target");
        fs::create_dir_all(&target).unwrap();
        let dirs = build_dirs(&ConsoleSession::new(), &root).unwrap();
        assert_eq!(dirs, [target.canonicalize().unwrap()]);
    }

    #[test]
    fn live_and_each_verified_slot_have_independent_locks_and_scripts() {
        let live = PathBuf::from("/project/target");
        let slots = live.join(crate::target_namespace::WORKTREES).join("key");
        let roots = [live, slots.join("a"), slots.join("b")];
        for selected in &roots {
            for destination in &roots {
                for file in ["debug/.cargo-lock", "debug/build/pkg/build-script-build"] {
                    assert_eq!(
                        in_destination(
                            std::slice::from_ref(selected),
                            &fs::metadata(".").unwrap(),
                            &destination.join(file)
                        )
                        .unwrap(),
                        selected == destination,
                    );
                }
            }
        }
    }

    #[test]
    fn a_live_store_does_not_hide_orphans_in_a_nested_store() {
        let base = crate::test_scratch::SCRATCH.dir("stray", "nested");
        let lock = base.metadata().unwrap();
        let outer = brokkr_build_store::Store::open(&base, &lock).unwrap();
        let inner = brokkr_build_store::Store::open(&outer.target().join("nested"), &lock).unwrap();
        let dirs = [base.canonicalize().unwrap()];
        let script = inner.target().join("debug/build/pkg/build-script-build");
        let other = outer.target().metadata().unwrap();
        assert!(!in_destination(&dirs, &other, &script).unwrap());
        assert!(in_destination(&dirs, &lock, &script).unwrap());
        drop(inner);
        assert!(in_destination(&dirs, &other, &script).unwrap());
        assert!(!in_destination(&dirs, &other, &outer.target().join("debug/.cargo-lock")).unwrap());
    }

    #[test]
    fn adopted_launches_and_their_unmarked_children_survive_both_walks() {
        let mut rows = table(&[
            (1, 0, "init"),
            (10, 1, "brokkr"),
            (20, 1, "cargo"),
            (30, 1, "cargo"),
            (40, 30, "helper"),
            (50, 40, "rustc"),
            (60, 30, "worker"),
        ]);
        let mut owner = foreign();
        owner.holder = Some(10);
        let id = "0123456789abcdef0123456789abcdef";
        owner.acquisition = brokkr_lock::AcqId::parse(id);
        mark_launches(&mut rows, &owner, ReapScope::Host, |pid, acq| {
            acq == id && matches!(pid, 20 | 40)
        });
        let roots = classify(&rows, &owner, ReapScope::Host);
        assert_eq!(roots.iter().map(|s| s.pid).collect::<Vec<_>>(), [30]);
        let children = collect_descendants(
            &rows,
            &[(0, rows[&30].identity)],
            &owner,
            ReapScope::Host,
            |_, _| true,
        );
        assert_eq!(children, [(1, rows[&60].identity)]);
    }

    #[test]
    fn target_scope_requires_a_cargo_flock_inside_a_build_directory() {
        use crate::process::spawn::{ChildPolicy, spawn};
        use std::io::{BufRead, BufReader};
        use std::process::Stdio;

        let scratch = crate::test_scratch::SCRATCH
            .dir("stray", "target_scope")
            .canonicalize()
            .unwrap();
        let dirs = [scratch.join("target")];
        let sibling = scratch.join("target-other");
        fs::create_dir(&dirs[0]).unwrap();
        fs::create_dir(&sibling).unwrap();
        let slot = dirs[0]
            .join(crate::target_namespace::WORKTREES)
            .join("key/a");
        fs::create_dir_all(&slot).unwrap();
        let lock = scratch.metadata().unwrap();
        let scope = ReapScope::TargetDirs(&dirs, &lock);
        let console = ConsoleSession::new();
        for (path, expected) in [
            (dirs[0].join(".cargo-lock"), true),
            (sibling.join(".cargo-lock"), false),
            (slot.join(".cargo-lock"), false),
            (dirs[0].join("other.lock"), false),
        ] {
            // The shell keeps the open file description after flock exits.
            // Its stdin holds it in place until the parent has read fdinfo.
            let mut command = ChildPolicy::plain_command("/bin/sh");
            command
                .args([
                    "-c",
                    r#"exec 9>"$1"; flock -xn 9 || exit 1; echo ready; read -r line"#,
                    "stray-lock",
                ])
                .arg(&path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let mut child = spawn(&console, command, None).unwrap();
            let mut ready = String::new();
            let readiness = BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready);
            let proc = PathBuf::from(format!("/proc/{}", child.id()));
            // Establish the grant independently so a failed fixture cannot
            // make the out-of-scope cases pass.
            let info = fs::read_to_string(proc.join("fdinfo/9"));
            let included = has_scoped_lock(&proc, scope, "cargo");
            drop(child.stdin.take());
            child.wait().unwrap();

            readiness.unwrap();
            assert_eq!(ready, "ready\n", "{path:?}");
            let id = FileId::from_path(&path).unwrap();
            assert!(fdinfo_flocks(&info.unwrap()).any(|(_, granted)| granted == id));
            assert_eq!(included.unwrap(), expected, "{path:?}");
        }
    }

    #[test]
    fn cargo_fmt_is_never_a_stray() {
        assert_eq!(
            cargo_subcommand(b"cargo\0fmt\0--check\0"),
            Some(b"fmt".as_slice())
        );
        assert_eq!(
            cargo_subcommand(b"/usr/bin/cargo\0+nightly\0--quiet\0fmt\0"),
            Some(b"fmt".as_slice())
        );
        assert_eq!(
            cargo_subcommand(b"cargo\0build\0-p\0fmt\0"),
            Some(b"build".as_slice())
        );
        assert_eq!(cargo_subcommand(b"cargo\0"), None);
        let mut t = table(&[
            (1, 0, "systemd"),
            (10, 1, "brokkr"),
            (20, 10, "cargo"),
            (30, 20, "cargo-fmt"),
            (40, 30, "rustfmt"),
        ]);
        t.get_mut(&20).unwrap().protection = Protection::Tree;
        assert!(classify(&t, &foreign(), ReapScope::Host).is_empty());
    }

    #[test]
    fn cargo_under_the_holder_is_not_a_stray() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "zsh"),
            (20, 10, "brokkr"),
            (30, 20, "cargo"),
            (40, 30, "rustc"),
        ]);
        assert!(
            classify(
                &t,
                &Ownership {
                    acquisition: None,
                    me: 999_999,
                    holder: Some(20),
                    foreign_ns: None,
                },
                ReapScope::Host,
            )
            .is_empty()
        );
        // And when the holder *is* this process.
        assert!(
            classify(
                &t,
                &Ownership {
                    acquisition: None,
                    me: 20,
                    holder: Some(20),
                    foreign_ns: None,
                },
                ReapScope::Host,
            )
            .is_empty()
        );
    }

    /// The impersonation the `comm` rule could not see: a shell copied to a file
    /// named `brokkr` exempted everything under it. Keyed on PIDs brokkr can
    /// actually vouch for, the same tree is entirely stray when no hold exists.
    #[test]
    fn a_process_merely_named_brokkr_does_not_exempt_its_cargo() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "zsh"),
            (20, 10, "brokkr"), // the impostor; the real holder is elsewhere
            (30, 20, "cargo"),
            (40, 30, "rustc"),
        ]);
        let pids: Vec<u32> = classify(&t, &foreign(), ReapScope::Host)
            .iter()
            .map(|s| s.pid)
            .collect();
        assert_eq!(pids, vec![40, 30]);
    }

    /// `cargo(caller) -> brokkr(us) -> cargo(ours)`: both caller and our work
    /// are inside the shared self/ancestor/descendant exemption boundary.
    #[test]
    fn stray_reaping_spares_our_ancestors_and_descendants() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "cargo"),   // our caller
            (20, 10, "brokkr"), // us, launched from that cargo
            (30, 20, "cargo"),  // our own work
            (40, 30, "rustc"),
        ]);
        let own = Ownership {
            acquisition: None,
            me: 20,
            holder: Some(20),
            foreign_ns: None,
        };
        // Neither the caller Cargo nor our child Cargo is a stray.
        let pids: Vec<u32> = classify(&t, &own, ReapScope::Host)
            .iter()
            .map(|s| s.pid)
            .collect();
        assert!(pids.is_empty());

        let out = collect_descendants(
            &t,
            &[(0, t[&10].identity)],
            &own,
            ReapScope::Host,
            |_, _| true,
        );
        let reached: Vec<u32> = out
            .iter()
            .map(|(_, identity)| identity.pid().get())
            .collect();
        assert!(
            reached.is_empty(),
            "descendant expansion must stop at the shared exemption boundary: {reached:?}"
        );
    }

    /// Overlapping roots must traverse each process once.
    #[test]
    fn descendant_expansion_visits_each_process_once() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "cargo"),
            (20, 10, "build_script_bu"),
            (30, 20, "cc"),
        ]);
        // Both roots cover 30; it must appear once.
        let roots = [(0, t[&10].identity), (1, t[&20].identity)];
        let out = collect_descendants(&t, &roots, &foreign(), ReapScope::Host, |_, _| true);
        let mut pids: Vec<u32> = out
            .iter()
            .map(|(_, identity)| identity.pid().get())
            .collect();
        pids.sort_unstable();
        assert_eq!(pids, vec![30]);
    }

    /// Every stray carries the typed process generation captured with its
    /// parent row.
    #[test]
    fn strays_keep_the_typed_identity_for_their_pid() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "rust-analyzer"),
            (20, 10, "cargo"),
        ]);
        let strays = classify(&t, &foreign(), ReapScope::Host);
        assert_eq!(strays.len(), 1);
        assert_eq!(strays[0].identity.start().get(), 2_000);
    }

    /// A guard that outlives the cargo above it is itself reapable now.
    #[test]
    fn the_rustc_guard_is_in_the_cargo_family() {
        assert!(is_cargo_family("brokkr-rustc-gu"));
        assert!(is_cargo_family("brokkr-rustc-guard"));
        assert!(is_cargo_family("brokkr-cargo"));
        assert!(is_cargo_executable("brokkr-cargo"));
        let name = brokkr_build_plan::COMPATIBLE;
        assert!(is_cargo_family(&name[..15]));
        assert!(is_cargo_executable(name));
        assert!(!is_cargo_executable("brokkr-cargo-env"));
        // brokkr itself must never be reapable.
        assert!(!is_cargo_family("brokkr"));
    }

    #[test]
    fn rust_analyzer_cargo_and_its_build_scripts_are_strays_leaves_first() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "rust-analyzer"),
            (20, 10, "cargo"),
            (30, 20, "build_script_bu"),
            (31, 20, "build_script_bu"),
        ]);
        let strays = classify(&t, &foreign(), ReapScope::Host);
        let pids: Vec<u32> = strays.iter().map(|s| s.pid).collect();
        assert_eq!(pids, vec![30, 31, 20]);
        assert!(
            strays
                .iter()
                .all(|s| s.started_by == "rust-analyzer (pid 10)"),
            "{strays:?}"
        );
    }

    #[test]
    fn comm_family_matches_truncated_build_script_names() {
        assert!(is_cargo_family("build_script_bu"));
        assert!(is_cargo_family("build-script-bu"));
        assert!(is_cargo_family("clippy-driver"));
        assert!(is_cargo_family("cargo-clippy"));
        assert!(!is_cargo_family("rust-analyzer"));
        assert!(!is_cargo_family("brokkr"));
    }

    #[test]
    fn reap_line_is_one_line_with_comm_counts_and_starter() {
        let t = table(&[
            (1, 0, "systemd"),
            (10, 1, "rust-analyzer"),
            (20, 10, "cargo"),
            (30, 20, "build_script_bu"),
            (31, 20, "build_script_bu"),
        ]);
        let strays = classify(&t, &foreign(), ReapScope::Host);
        let line = reap_line(&ReapReport {
            roots_signalled: strays.len(),
            strays_signalled: strays.iter().collect(),
            ..ReapReport::default()
        });
        assert!(!line.contains('\n'));
        assert_eq!(
            line,
            "SIGKILL sent to 3 stray cargo processes (build_script_bu x2, cargo) started by rust-analyzer"
        );
    }

    #[test]
    fn own_process_tree_reads_without_panicking() {
        // Whatever is running on the test host, the scan must be total.
        let _result = find(ReapScope::Host, |_| {});
    }
}
