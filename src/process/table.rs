//! The shared `/proc/PID/stat` parser (`ProcStat`) and best-effort procfs
//! snapshots (`ProcTable`).

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use super::{Pid, ProcIdentity, StartTicks};

brokkr_policy::declare! {
    pub(crate) PROCESS_TABLE_POLICIES in "src/process/table.rs" {
        // Bound both the shutdown and diagnostic walks over one procfs census.
        const MAX_DESCENDANTS: Count(usize) = 65_536;
        "Process descendant row cap";
    }
}

/// The identity and fields brokkr consumes from one `/proc/<pid>/stat` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcStat {
    identity: ProcIdentity,
    comm: String,
    state: char,
    parent: Option<Pid>,
    /// The process group id (`pgrp`, field 5); `None` for 0.
    group: Option<Pid>,
    user_ticks: u64,
    system_ticks: u64,
    minor_faults: u64,
    major_faults: u64,
    num_threads: u64,
    virtual_bytes: u64,
    rss_pages: Option<u64>,
}

enum StatRow {
    Present(ProcStat),
    Reaped(Pid),
}

impl ProcStat {
    /// Read and parse one process row.
    pub fn read(pid: Pid) -> io::Result<Self> {
        Self::read_at(Path::new("/proc"), pid)
    }

    pub(crate) fn read_at(procfs: &Path, pid: Pid) -> io::Result<Self> {
        let path = procfs.join(format!("{}/stat", pid.get()));
        Self::read_checked(path, Some(pid))
    }

    /// Read this process through procfs's `/proc/self` alias.
    pub fn read_self() -> io::Result<Self> {
        Self::read_path("/proc/self/stat")
    }

    pub(crate) fn read_path(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::read_checked(path, None)
    }

    fn read_checked(path: impl AsRef<Path>, expected: Option<Pid>) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let row = Self::parse_row(&bytes)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid /proc stat row"))?;
        let pid = match &row {
            StatRow::Present(stat) => stat.identity.pid(),
            StatRow::Reaped(pid) => *pid,
        };
        if expected.is_some_and(|requested| requested != pid) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "proc stat PID did not match requested PID",
            ));
        }
        match row {
            StatRow::Present(stat) => Ok(stat),
            StatRow::Reaped(_) => Err(io::Error::from_raw_os_error(libc::ESRCH)),
        }
    }

    /// A row can disappear between reads during ordinary process exit.
    pub(crate) fn is_missing(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    #[cfg(test)]
    pub fn parse(text: &str) -> Option<Self> {
        Self::parse_bytes(text.as_bytes())
    }

    pub(super) fn parse_bytes(bytes: &[u8]) -> Option<Self> {
        match Self::parse_row(bytes)? {
            StatRow::Present(stat) => Some(stat),
            StatRow::Reaped(_) => None,
        }
    }

    /// The command field can contain arbitrary bytes, including spaces and
    /// parentheses. Decode only that field lossily for display. Its final
    /// `)` marks the start of the fixed fields, which must be valid text.
    fn parse_row(bytes: &[u8]) -> Option<StatRow> {
        let open = bytes.iter().position(|b| *b == b'(')?;
        let close = bytes.iter().rposition(|b| *b == b')')?;
        let pid = std::str::from_utf8(&bytes[..open])
            .ok()?
            .trim()
            .parse()
            .ok()
            .and_then(Pid::new)?;
        let comm = String::from_utf8_lossy(bytes.get(open + 1..close)?).into_owned();
        let tail = std::str::from_utf8(bytes.get(close + 1..)?).ok()?;
        let fields: Vec<&str> = tail.split_ascii_whitespace().collect();
        let state = fields.first()?.as_bytes();
        let [state] = state else {
            return None;
        };
        if !state.is_ascii_alphabetic() {
            return None;
        }
        let state = char::from(*state);
        // Only a genuine zero marks the end of a parent chain. A malformed
        // field is a failed row, so ancestry checks cannot treat it as a root.
        let parent = Pid::new(fields.get(1)?.parse::<u32>().ok()?);
        let user_ticks = fields.get(11)?.parse().ok()?;
        let system_ticks = fields.get(12)?.parse().ok()?;
        let minor_faults = fields.get(7)?.parse().ok()?;
        let major_faults = fields.get(9)?.parse().ok()?;
        let num_threads = fields.get(17)?.parse().ok()?;
        let start = StartTicks::new(fields.get(19)?.parse().ok()?);
        let virtual_bytes = fields.get(20)?.parse().ok()?;
        let rss_pages = fields.get(21).and_then(|v| v.parse().ok());
        // Linux can finish a stat read during reap with a detached process
        // group. Validate every required field before counting this as exit.
        let group = *fields.get(2)?;
        if state == 'X' && group == "-1" {
            return Some(StatRow::Reaped(pid));
        }
        let group = Pid::new(group.parse::<u32>().ok()?);
        Some(StatRow::Present(Self {
            identity: ProcIdentity::new(pid, start),
            comm,
            state,
            parent,
            group,
            user_ticks,
            system_ticks,
            minor_faults,
            major_faults,
            num_threads,
            virtual_bytes,
            rss_pages,
        }))
    }

    pub const fn identity(&self) -> ProcIdentity {
        self.identity
    }

    pub const fn start(&self) -> StartTicks {
        self.identity.start()
    }

    pub fn comm(&self) -> &str {
        &self.comm
    }

    pub const fn state(&self) -> char {
        self.state
    }

    pub const fn parent(&self) -> Option<Pid> {
        self.parent
    }

    pub const fn group(&self) -> Option<Pid> {
        self.group
    }

    pub const fn user_ticks(&self) -> u64 {
        self.user_ticks
    }

    pub const fn system_ticks(&self) -> u64 {
        self.system_ticks
    }

    pub const fn minor_faults(&self) -> u64 {
        self.minor_faults
    }

    pub const fn major_faults(&self) -> u64 {
        self.major_faults
    }

    pub const fn num_threads(&self) -> u64 {
        self.num_threads
    }

    pub const fn virtual_bytes(&self) -> u64 {
        self.virtual_bytes
    }

    /// Resident set size in pages (`rss`, field 24). An absent or unusable
    /// value leaves RSS unknown while the process identity remains usable.
    pub const fn rss_pages(&self) -> Option<u64> {
        self.rss_pages
    }
}

/// One best-effort procfs snapshot. It is coherent per row, not atomic across
/// all processes; each row's parent and start identity come from one read.
#[derive(Debug, Default)]
pub struct ProcTable {
    rows: HashMap<Pid, ProcStat>,
    gaps: Vec<Gap>,
}

/// One unexpected failure enumerating or reading a visible entry.
#[derive(Debug)]
pub(crate) struct Gap {
    /// The entry whose row was not read. `None` when the listing itself
    /// failed, which can hide any process.
    pub(crate) pid: Option<Pid>,
    pub(crate) reason: String,
}

impl ProcTable {
    /// Capture readable numeric process entries under `/proc`. Callers
    /// deciding whether evidence is sufficient should check `incomplete()`.
    pub fn snapshot() -> io::Result<Self> {
        Self::snapshot_while(|| true)
    }

    pub(crate) fn snapshot_at(procfs: &Path) -> io::Result<Self> {
        Self::snapshot_at_while(procfs, || true)
    }

    pub(crate) fn snapshot_while(active: impl Fn() -> bool) -> io::Result<Self> {
        Self::snapshot_at_while(Path::new("/proc"), active)
    }

    fn snapshot_at_while(procfs: &Path, active: impl Fn() -> bool) -> io::Result<Self> {
        let entries = std::fs::read_dir(procfs)?
            .take_while(|_| active())
            .map(|entry| entry.map(|entry| entry.file_name()));
        let table = Self::from_entries(entries, |pid| ProcStat::read_at(procfs, pid));
        if active() {
            Ok(table)
        } else {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "process census was stopped",
            ))
        }
    }

    pub(crate) fn from_entries(
        entries: impl IntoIterator<Item = io::Result<OsString>>,
        read_stat: impl Fn(Pid) -> io::Result<ProcStat>,
    ) -> Self {
        let mut table = Self::default();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    table.gaps.push(Gap {
                        pid: None,
                        reason: format!("cannot list /proc: {error}"),
                    });
                    continue;
                }
            };
            let Some(pid) = entry
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
                .and_then(Pid::new)
            else {
                continue;
            };
            match read_stat(pid) {
                Ok(stat) => {
                    table.rows.insert(pid, stat);
                }
                Err(error) if ProcStat::is_missing(&error) => {}
                Err(error) => table.gaps.push(Gap {
                    pid: Some(pid),
                    reason: format!("cannot read /proc/{}/stat: {error}", pid.get()),
                }),
            }
        }
        table
    }

    /// The first unexpected failure enumerating or reading a visible entry.
    /// Mount and namespace visibility can omit entries outright. Fork and
    /// exit can move processes between reads, including when this is `None`.
    pub(crate) fn incomplete(&self) -> Option<&str> {
        self.gaps.first().map(|gap| gap.reason.as_str())
    }

    /// Every such failure, for a caller that can tell which ones matter to it.
    pub(crate) fn gaps(&self) -> &[Gap] {
        &self.gaps
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Pid, &ProcStat)> {
        self.rows.iter()
    }

    pub(crate) fn get(&self, pid: Pid) -> Option<&ProcStat> {
        self.rows.get(&pid)
    }

    /// Descendants in preorder, with siblings oldest first and direct
    /// children at depth zero. Reverse the result for leaf-first signalling.
    /// The flag records whether the cap omitted any rows.
    pub(crate) fn descendants(&self, root: Pid) -> (Vec<(usize, &ProcStat)>, bool) {
        let mut children = HashMap::<Pid, Vec<&ProcStat>>::new();
        for (&pid, stat) in &self.rows {
            if pid != root
                && let Some(parent) = stat.parent()
            {
                children.entry(parent).or_default().push(stat);
            }
        }
        let mut stack = vec![(None, root, 0)];
        let mut out = Vec::new();
        while let Some((row, pid, depth)) = stack.pop() {
            if let Some(row) = row {
                out.push((depth - 1, row));
                if out.len() == MAX_DESCENDANTS {
                    let truncated = !stack.is_empty() || children.contains_key(&pid);
                    return (out, truncated);
                }
            }
            // Each PID has only one row and each child list is consumed
            // once. Excluding the root row also prevents a census cycle
            // involving the root from revisiting it.
            if let Some(mut kids) = children.remove(&pid) {
                kids.sort_unstable_by_key(|row| (row.start(), row.identity().pid()));
                stack.extend(
                    kids.into_iter()
                        .rev()
                        .map(|row| (Some(row), row.identity().pid(), depth + 1)),
                );
            }
        }
        (out, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_name_bytes_do_not_hide_identity_or_turn_missing_rss_into_zero() {
        let stat =
            ProcStat::parse_bytes(b"101 (work) er\xff) S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0")
                .expect("valid stat with a non-UTF-8 name");
        assert_eq!(stat.identity().pid().get(), 101);
        assert_eq!(stat.start().get(), 5);
        assert_eq!(stat.rss_pages(), None);
        let malformed = "101 (worker) S bad 1 1 0 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0";
        assert!(ProcStat::parse(malformed).is_none());
    }

    #[test]
    fn snapshot_skips_reaped_rows_but_reports_malformed_ones() {
        let procfs = crate::test_scratch::SCRATCH.dir("process_table", "reap");
        let process = procfs.join("101");
        std::fs::create_dir(&process).expect("create process");
        let snapshot = |row: &str| {
            std::fs::write(process.join("stat"), row).expect("write stat");
            ProcTable::snapshot_at(&procfs).expect("read snapshot")
        };
        let reaped = "101 (worker) X 0 -1 -1 0 -1 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0";
        let table = snapshot(reaped);
        assert!(table.incomplete().is_none());
        assert_eq!(table.iter().count(), 0);
        for invalid in [
            reaped.replace("101", "102"),
            reaped.replace("X 0", "S 0"),
            reaped.replace("X 0", "X bad"),
            reaped.replace("0 -1 -1", "0 -2 -1"),
            reaped.replace("5 0 0", "bad 0 0"),
        ] {
            assert!(snapshot(&invalid).incomplete().is_some(), "{invalid}");
        }
    }

    #[test]
    fn snapshot_reports_entry_and_stat_errors_but_tolerates_exits() {
        let read_stat = |pid: Pid| match pid.get() {
            101 => Ok(
                ProcStat::parse("101 (worker) S 1 1 1 0 0 0 0 0 0 0 0 0 0 0 0 1 0 5 0 0")
                    .expect("valid stat"),
            ),
            102 => Err(io::Error::from_raw_os_error(libc::ENOENT)),
            103 => Err(io::Error::from_raw_os_error(libc::ESRCH)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "bad row")),
        };
        let pids = || ["self", "101", "102", "103"].map(|name| Ok(OsString::from(name)));
        let table = ProcTable::from_entries(pids(), read_stat);
        assert_eq!(table.iter().count(), 1);
        assert!(table.incomplete().is_none());

        let table = ProcTable::from_entries(
            pids().into_iter().chain([Ok(OsString::from("104"))]),
            read_stat,
        );
        assert_eq!(table.iter().count(), 1);
        assert!(
            table
                .incomplete()
                .is_some_and(|error| error.contains("/proc/104/stat"))
        );

        let entry_error = Err(io::Error::other("entry failed"));
        let table = ProcTable::from_entries(pids().into_iter().chain([entry_error]), read_stat);
        assert_eq!(table.iter().count(), 1);
        assert!(
            table
                .incomplete()
                .is_some_and(|error| error.contains("entry failed"))
        );
    }
}
