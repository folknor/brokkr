//! A process subtree snapshot for watchdog shutdown. It includes each live
//! descendant's age and command line, and each identifiable file-lock wait
//! with its path and reported holder PID when available.
//!
//! A time ceiling names the phase whose clock ran out, which is not always
//! what the run was waiting on: a background script check runs beside the
//! phases, and a cargo blocked on another cargo's lock (`Blocking waiting for
//! file lock`, printed into a captured stream nobody sees) looks from outside
//! like a phase that simply never finished. The kernel marks blocked requests
//! with `->` under the corresponding grant in `/proc/locks`. The report uses
//! those requests to show where the processes are blocked.

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::{Pid, ProcIdentity, ProcStat, ProcTable};

/// One process of the subtree, in tree order.
#[derive(Debug)]
pub(crate) struct InFlight {
    /// Distance from the root: 0 for the root's own children.
    pub depth: usize,
    pub pid: u32,
    /// Seconds since the process started, when computable.
    pub age_secs: Option<u64>,
    /// The command line, or `[comm]` when it cannot be read.
    pub command: String,
    /// Identified requests for this process, in `/proc/locks` order.
    pub waits_on: Vec<LockWait>,
}

/// A file lock a process is blocked on.
#[derive(Debug)]
pub(crate) struct LockWait {
    /// The locked file, when one of the waiter's descriptors names it.
    pub path: Option<String>,
    /// The PID reported on the grant and a command line from the snapshot,
    /// when known. A flock can outlive its original caller through inherited
    /// descriptors. Procfs can keep the original PID after that caller exits.
    /// An open-file-description lock has no process owner to name.
    pub holder: Option<(u32, String)>,
}

/// The live descendants of `root`, parents before their children and
/// siblings oldest first, and the identified lock waits for `root` itself.
pub(crate) fn subtree(root: u32) -> (Vec<InFlight>, Vec<LockWait>) {
    subtree_at(Path::new("/proc"), root)
}

fn subtree_at(procfs: &Path, root: u32) -> (Vec<InFlight>, Vec<LockWait>) {
    let Ok(table) = ProcTable::snapshot_at(procfs) else {
        return (Vec::new(), Vec::new());
    };
    let locks = fs::read_to_string(procfs.join("locks"))
        .map(|text| parse_locks(&text))
        .unwrap_or_default();
    let uptime = uptime_secs(procfs);
    let hz = super::clock_ticks_per_second();

    let stats: HashMap<_, _> = table.iter().map(|(&pid, stat)| (pid, stat)).collect();
    let mut grant_pids = HashMap::new();
    let mut requests_by_pid = HashMap::<_, Vec<_>>::new();
    for row in &locks {
        if row.blocked {
            // A request without a PID cannot be attributed to a process.
            if let Some(pid) = row.pid {
                requests_by_pid.entry(pid).or_default().push(row);
            }
        } else {
            grant_pids
                .entry((row.id, row.dev, row.inode))
                .or_insert(row.pid);
        }
    }
    let lock_waits = |process: &ProcDirectory| {
        requests_by_pid
            .get(&process.pid)
            .into_iter()
            .flatten()
            .map(|request| {
                let holder_pid = grant_pids
                    .get(&(request.id, request.dev, request.inode))
                    .copied()
                    .flatten();
                lock_wait(procfs, process, request, holder_pid, &stats)
            })
            .collect::<Vec<_>>()
    };

    let mut children: HashMap<u32, Vec<&ProcStat>> = HashMap::new();
    for (_, stat) in table.iter() {
        children
            .entry(stat.parent().map_or(0, Pid::get))
            .or_default()
            .push(stat);
    }
    for kids in children.values_mut() {
        kids.sort_by_key(|stat| (stat.start(), stat.identity().pid().get()));
    }

    let mut out = Vec::new();
    let mut stack: Vec<(usize, &ProcStat)> = children
        .get(&root)
        .map(|kids| kids.iter().rev().map(|stat| (0, *stat)).collect())
        .unwrap_or_default();
    // Bounded like `shutdown::descendants`: an inconsistent snapshot (a pid
    // reused mid-scan) could hold a cycle.
    while let Some((depth, stat)) = stack.pop() {
        if out.len() > 65_536 {
            break;
        }
        let pid = stat.identity().pid().get();
        let age_secs = match (uptime, hz) {
            (Some(up), Some(hz)) => Some(up.saturating_sub(stat.start().get() / hz)),
            _ => None,
        };
        let process = ProcDirectory::open(procfs, stat.identity());
        let command = process
            .as_ref()
            .and_then(ProcDirectory::command_line)
            .unwrap_or_else(|| format!("[{}]", stat.comm()));
        out.push(InFlight {
            depth,
            pid,
            age_secs,
            command,
            waits_on: process.as_ref().map(lock_waits).unwrap_or_default(),
        });
        if let Some(kids) = children.get(&pid) {
            stack.extend(kids.iter().rev().map(|kid| (depth + 1, *kid)));
        }
    }
    let own_waits = Pid::new(root)
        .and_then(|pid| stats.get(&pid))
        .and_then(|stat| ProcDirectory::open(procfs, stat.identity()))
        .as_ref()
        .map(lock_waits)
        .unwrap_or_default();
    (out, own_waits)
}

/// One row of `/proc/locks`.
#[derive(Debug, PartialEq, Eq)]
struct LockRow {
    /// The lock ID shared by a grant and its tree of blocked requests.
    id: u64,
    /// A `->` row marks a blocked request in that tree.
    blocked: bool,
    /// Nonpositive values have no local process to identify. They include
    /// open-file-description locks, remote locks and invisible owners.
    pid: Option<Pid>,
    dev: libc::dev_t,
    inode: u64,
}

/// Parse `/proc/locks`. Rows look like
/// `3: FLOCK  ADVISORY  WRITE 4242 08:02:1234 0 EOF`, and a blocked request
/// like `3: -> FLOCK  ADVISORY  WRITE 4243 08:02:1234 0 EOF`. A row that does
/// not parse is skipped: the report is best-effort, never a failure.
fn parse_locks(text: &str) -> Vec<LockRow> {
    text.lines()
        .filter_map(|line| {
            let (id, rest) = line.split_once(':')?;
            let id = id.trim().parse().ok()?;
            let mut fields = rest.split_whitespace().peekable();
            let blocked = fields.next_if_eq(&"->").is_some();
            // kind, advisory/mandatory, access mode, then the pid.
            let pid: libc::pid_t = fields.nth(3)?.parse().ok()?;
            let pid = u32::try_from(pid).ok().and_then(Pid::new);
            let mut location = fields.next()?.split(':');
            let major = u32::from_str_radix(location.next()?, 16).ok()?;
            let minor = u32::from_str_radix(location.next()?, 16).ok()?;
            let inode = location.next()?.parse().ok()?;
            if location.next().is_some() {
                return None;
            }
            Some(LockRow {
                id,
                blocked,
                pid,
                dev: libc::makedev(major, minor),
                inode,
            })
        })
        .collect()
}

fn lock_wait(
    procfs: &Path,
    process: &ProcDirectory,
    request: &LockRow,
    holder_pid: Option<Pid>,
    stats: &HashMap<Pid, &ProcStat>,
) -> LockWait {
    let holder = holder_pid.map(|pid| {
        let command = stats
            .get(&pid)
            .and_then(|stat| ProcDirectory::open(procfs, stat.identity()))
            .and_then(|holder| holder.command_line())
            .unwrap_or_else(|| "?".to_owned());
        (pid.get(), command)
    });
    LockWait {
        path: process.locked_path(request.dev, request.inode),
        holder,
    }
}

/// A process directory verified against the snapshot. Procfs lookups through
/// its descriptor stay on this generation even when the numeric PID changes.
struct ProcDirectory {
    pid: Pid,
    dir: File,
}

impl ProcDirectory {
    fn open(procfs: &Path, identity: ProcIdentity) -> Option<Self> {
        let pid = identity.pid();
        let dir = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
            .open(procfs.join(pid.get().to_string()))
            .ok()?;
        let raw = fs::read(fd_path(&dir).join("stat")).ok()?;
        let stat = ProcStat::parse(&String::from_utf8_lossy(&raw))?;
        (stat.identity() == identity).then_some(Self { pid, dir })
    }

    /// Find the path of a descriptor open on the requested device and inode.
    fn locked_path(&self, dev: libc::dev_t, inode: u64) -> Option<String> {
        let fds = fs::read_dir(fd_path(&self.dir).join("fd")).ok()?;
        for fd in fds.flatten() {
            // Pin the target too. The waiter can close and reuse its fd
            // between checking the inode and reading the path.
            let Ok(file) = File::options()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(fd.path())
            else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if meta.dev() == dev
                && meta.ino() == inode
                && let Ok(path) = fs::read_link(fd_path(&file))
            {
                return Some(path.display().to_string());
            }
        }
        None
    }

    /// Command line with NULs as spaces and credentials redacted.
    fn command_line(&self) -> Option<String> {
        let raw = fs::read(fd_path(&self.dir).join("cmdline")).ok()?;
        let text: String = String::from_utf8_lossy(&raw)
            .split('\0')
            .filter(|arg| !arg.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return None;
        }
        let text = crate::history::redact_secret_text(&text);
        Some(crate::lockfile::observe::clip(&text))
    }
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn uptime_secs(procfs: &Path) -> Option<u64> {
    let text = fs::read_to_string(procfs.join("uptime")).ok()?;
    let secs = text.split_whitespace().next()?.split('.').next()?;
    secs.parse().ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn locks_parse_granted_and_blocked_rows() {
        let text = "1: POSIX  ADVISORY  WRITE 900 103:12345:77 0 EOF\n\
                    3: FLOCK  ADVISORY  WRITE 4242 08:02:1234 0 EOF\n\
                    3: -> FLOCK  ADVISORY  WRITE 4243 08:02:1234 0 EOF\n\
                    4: OFDLCK  ADVISORY  WRITE -1 08:02:9876 0 EOF\n\
                    4: -> OFDLCK  ADVISORY  WRITE -1 08:02:9876 0 EOF\n\
                    garbage\n";
        let rows = parse_locks(text);
        assert_eq!(rows.len(), 5, "{rows:?}");
        assert_eq!(
            rows[2],
            LockRow {
                id: 3,
                blocked: true,
                pid: Pid::new(4243),
                dev: libc::makedev(8, 2),
                inode: 1234
            }
        );
        assert!(!rows[1].blocked);
        assert_eq!(rows[0].dev, libc::makedev(259, 0x12345));
        assert_eq!(rows[3].pid, None);
        assert!(!rows[3].blocked);
        assert_eq!(rows[4].pid, None);
        assert!(rows[4].blocked);
    }

    #[test]
    fn known_wait_keeps_its_path_when_the_grant_has_no_process_owner() {
        let procfs = crate::test_scratch::scratch("inflight", "ofd_wait");
        write_process(&procfs, 40, 1, 10, b"root\0");
        write_process(&procfs, 41, 1, 11, b"holder\0--arg\0");
        write_process(&procfs, 42, 40, 12, b"waiter\0");
        let fd_dir = procfs.join("42/fd");
        fs::create_dir(&fd_dir).unwrap();
        let path = procfs.join("held.lock");
        fs::write(&path, b"").unwrap();
        let path = fs::canonicalize(path).unwrap();
        std::os::unix::fs::symlink(&path, fd_dir.join("7")).unwrap();
        let meta = fs::metadata(&path).unwrap();
        let major = libc::major(meta.dev());
        let minor = libc::minor(meta.dev());
        let inode = meta.ino();
        let named = "4: FLOCK ADVISORY WRITE 41 08:02:1234 0 EOF\n\
                     4: -> FLOCK ADVISORY WRITE 42 08:02:1234 0 EOF\n";
        fs::write(
            procfs.join("locks"),
            format!(
                "3: OFDLCK ADVISORY WRITE -1 {major:x}:{minor:x}:{inode} 0 EOF\n\
                 3: -> POSIX ADVISORY WRITE 42 {major:x}:{minor:x}:{inode} 0 EOF\n\
                 3: -> OFDLCK ADVISORY WRITE -1 {major:x}:{minor:x}:{inode} 0 EOF\n\
                 {named}"
            ),
        )
        .unwrap();
        let (rows, own_waits) = subtree_at(&procfs, 40);
        assert!(own_waits.is_empty());
        assert_eq!(rows.len(), 1);
        let waits = &rows[0].waits_on;
        assert_eq!(waits.len(), 2);
        let wait = &waits[0];
        assert_eq!(wait.path.as_deref(), path.to_str());
        assert_eq!(wait.holder, None);
        assert_eq!(waits[1].holder, Some((41, "holder --arg".to_owned())));
    }

    #[test]
    fn process_directory_stays_bound_to_the_verified_generation() {
        let procfs = crate::test_scratch::scratch("inflight", "process_directory");
        let old = write_process(&procfs, 42, 40, 12, b"old\0");
        let opened = ProcDirectory::open(&procfs, old).unwrap();
        fs::rename(procfs.join("42"), procfs.join("previous")).unwrap();
        let new = write_process(&procfs, 42, 40, 13, b"new\0");

        assert!(ProcDirectory::open(&procfs, old).is_none());
        assert_eq!(opened.command_line().as_deref(), Some("old"));
        let replacement = ProcDirectory::open(&procfs, new).unwrap();
        assert_eq!(replacement.command_line().as_deref(), Some("new"));
    }

    fn write_process(
        procfs: &Path,
        pid: u32,
        parent: u32,
        start: u64,
        command: &[u8],
    ) -> ProcIdentity {
        let dir = procfs.join(pid.to_string());
        fs::create_dir(&dir).unwrap();
        let stat =
            format!("{pid} (fixture) S {parent} 1 1 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 {start} 0");
        fs::write(dir.join("stat"), &stat).unwrap();
        fs::write(dir.join("cmdline"), command).unwrap();
        ProcStat::parse(&stat).unwrap().identity()
    }

    /// A real flock wait between two processes of this test is reported, with
    /// the path and the holder.
    #[test]
    fn a_child_blocked_on_a_flock_is_reported_with_path_and_holder() {
        use std::os::fd::AsRawFd;
        let dir = crate::test_scratch::scratch("inflight", "flock_wait");
        let path = dir.join("held.lock");
        let file = std::fs::File::create(&path).unwrap();
        // SAFETY: an owned open descriptor.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        let mut child = std::process::Command::new("flock")
            .arg(&path)
            .arg("true")
            .spawn()
            .unwrap();
        let me = std::process::id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let row = loop {
            let (rows, _) = subtree(me);
            if let Some(row) = rows
                .into_iter()
                .find(|r| r.pid == child.id() && !r.waits_on.is_empty())
            {
                break row;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the child never showed as blocked"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        drop(file);
        child.wait().unwrap();
        let wait = row.waits_on.into_iter().next().unwrap();
        // The kernel names the lock by its resolved path, so a scratch dir
        // reached through a symlinked target dir must be compared resolved.
        let resolved = std::fs::canonicalize(&path).unwrap();
        assert_eq!(
            wait.path.as_deref(),
            Some(resolved.display().to_string().as_str())
        );
        assert_eq!(wait.holder.map(|(pid, _)| pid), Some(me));
        assert!(row.command.contains("flock"), "{}", row.command);
    }
}
