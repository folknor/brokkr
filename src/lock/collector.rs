//! The process sample behind `brokkr lock`: which processes belong to the
//! hold, and what each is doing.
//!
//! Membership has three sources, each with its own blind spots, so the union
//! is reported and every row says which found it:
//!
//! - **token** (`T`): every same-user process whose `/proc/<pid>/environ`
//!   carries this acquisition's `BROKKR_EXEC=<id>.<seq>`, stamped at the spawn
//!   choke point and inherited by everything below - so it survives an
//!   ancestor's exit, a double fork and reparenting. `environ` is the
//!   environment of the process's last exec, so a later in-process change is
//!   invisible to it: membership and attribution are observations.
//! - **descendant** (`D`): the parent-PID walk from the holder, which catches
//!   a child that dropped its environment.
//! - **cgroup** (`C`): members of the hold's cgroup, where one exists and its
//!   PIDs mean the same thing to `/proc` as to the holder.
//!
//! With a known tick rate, a sample uses two scans about [`SAMPLE_GAP`] apart.
//! A row's CPU rate is the change in its CPU ticks over the time between its
//! two reads, given only when the same process carried the same token value
//! in both.
//!
//! The holder runs [`Collector`] on its own thread, one collection at a time
//! and no more often than [`MIN_REFRESH`]; the control socket serves the
//! cached sample with its age and never waits on a collection. The
//! reader-side fallback (`brokkr lock` when the holder does not answer) calls
//! [`sample`] directly with the holder's PID as root.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::num::NonZeroU32;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::observe::{Observed, names_acquisition, parse_exec, sanitize};
use super::report::{CgroupRow, Inventory, ProcRow, SampleCounts, SampleView};
use brokkr_child_env::EXEC_ENV;

brokkr_policy::declare! {
    pub(crate) COLLECTOR_POLICIES in "src/lock/collector.rs" {
        /// Time between a sample's two scans.
        pub(crate) const SAMPLE_GAP: Milliseconds = 250;
        "Lock status process sampling interval";
        /// The least time between two collections the holder starts.
        const MIN_REFRESH: Milliseconds = 750;
        "Minimum interval between lock sample starts";
        /// Most bytes of one environment block inspected.
        const MAX_ENVIRON: Bytes(u64) = 1 << 20;
        "Lock process environment read cap";
        /// Most bytes of one command line kept.
        const MAX_CMDLINE: Bytes(u64) = 4096;
        "Lock process command line read cap";
        const MAX_COMMAND_CHARS: Chars(usize) = 300;
        "Lock process command display cap";
    }
}

/// What to sample.
pub(crate) struct SampleSpec<'a> {
    /// The acquisition id whose token marks members, if known.
    pub(crate) acq: Option<&'a str>,
    /// The holder in this procfs, when known. Excluded from the rows and
    /// used as the root of the descendant walk.
    pub(crate) root: Option<u32>,
    /// PIDs from `/proc` mean what they mean to the holder.
    pub(crate) pids_meaningful: bool,
    /// The holder's observation table, for launch labels.
    pub(crate) observed: Option<&'a Observed>,
    /// The holder's start in raw procfs ticks, a conservative cutoff when
    /// the hold's start cannot be converted to ticks or is unknown.
    pub(crate) began_ticks: Option<u64>,
}

struct Seen {
    stat: crate::process::ProcStat,
    token: Option<String>,
    at: Instant,
}

struct CpuReading {
    ticks: u64,
    token: Option<String>,
    at: Instant,
}

impl CpuReading {
    fn rate_for(&self, after: &Seen, clk: u64) -> Option<u64> {
        if self.token != after.token {
            return None;
        }
        let ticks = cpu_ticks(&after.stat).checked_sub(self.ticks)?;
        let dt = after.at.saturating_duration_since(self.at).as_secs_f64();
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        (dt > 0.0).then(|| (ticks as f64 / clk as f64 / dt * 1000.0).round() as u64)
    }
}

struct Scan {
    members: HashMap<(u32, u64), (Seen, String)>,
    inventory: Inventory,
    unreadable: usize,
    /// The cgroup inventory this pass read, as (count, complete), when it
    /// enumerated the group.
    cgroup_members: Option<(usize, bool)>,
}

/// Two scans and the rows they describe.
pub(crate) fn sample(spec: &SampleSpec<'_>) -> SampleView {
    let started = Instant::now();
    let cgroup = spec.observed.and_then(Observed::cgroup);
    let clk = crate::process::clock_ticks_per_second();
    let cg_first = cgroup.and_then(|c| c.cpu_usec().map(|u| (u, Instant::now())));
    // Only the counter, token and timestamp from the first pass contribute
    // to the delta. Drop its stat and membership data before scanning again.
    let first: HashMap<_, _> = if clk.is_some() {
        scan(spec, cgroup, None)
            .members
            .into_iter()
            .map(|(id, (seen, _))| {
                (
                    id,
                    CpuReading {
                        ticks: cpu_ticks(&seen.stat),
                        token: seen.token,
                        at: seen.at,
                    },
                )
            })
            .collect()
    } else {
        HashMap::new()
    };
    std::thread::sleep(SAMPLE_GAP);
    let cutoff = spec
        .observed
        .and_then(|o| {
            let began_ms =
                millis(crate::process::uptime()?).saturating_sub(millis(o.began().elapsed()));
            Some(
                began_ms
                    .saturating_sub(1000)
                    .saturating_mul(u64::from(clk?.get()))
                    .div_ceil(1000),
            )
        })
        .or(spec.began_ticks);
    let second = scan(spec, cgroup, cutoff);
    let cg_second = cgroup.and_then(|c| c.cpu_usec().map(|u| (u, Instant::now())));

    let page_kb = page_size_kb();
    let uptime = crate::process::uptime();

    let mut rows = Vec::new();
    let mut counts = SampleCounts::default();
    let mut cpu_total = 0u64;
    let mut rss_total = 0u64;
    let mut rss_missing = 0;
    for ((pid, start), (seen, via)) in second.members {
        let rate = clk.and_then(|clk| {
            first
                .get(&(pid, start))?
                .rate_for(&seen, u64::from(clk.get()))
        });
        let Some(row) = describe(pid, &seen, via, rate, clk, page_kb, uptime, spec) else {
            continue;
        };
        if let Some(rate) = rate {
            counts.cpu_rated += 1;
            cpu_total = cpu_total.saturating_add(rate);
        }
        counts.zombies += usize::from(row.state == 'Z');
        if let Some(kb) = row.rss_kb {
            rss_total = rss_total.saturating_add(kb);
        } else {
            rss_missing += 1;
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| {
        (a.state == 'Z')
            .cmp(&(b.state == 'Z'))
            .then(b.cpu_milli.cmp(&a.cpu_milli))
            .then(b.age_ms.cmp(&a.age_ms))
            .then(a.pid.cmp(&b.pid))
    });
    let mut sample = SampleView {
        age_ms: 0,
        interval_ms: millis(started.elapsed()),
        pids_meaningful: spec.pids_meaningful,
        inventory: second.inventory,
        observed: rows.len(),
        omitted: 0,
        unreadable: second.unreadable,
        cpu_milli_total: cpu_total,
        rss_kb_total: rss_total,
        rss_missing,
        counts: Some(counts),
        rows,
        cgroup: cgroup.map(|c| cgroup_row(c, cg_first, cg_second, second.cgroup_members)),
    };
    sample.bound_rows();
    sample
}

fn cgroup_row(
    cgroup: &super::cgroup::CgroupView,
    first: Option<(u64, Instant)>,
    second: Option<(u64, Instant)>,
    membership: Option<(usize, bool)>,
) -> CgroupRow {
    let (members, complete) = membership.unwrap_or_else(|| {
        let inventory = cgroup.members();
        (inventory.pids.len(), inventory.complete)
    });
    CgroupRow {
        name: cgroup.name.clone(),
        since_entry_ms: millis(cgroup.entered.elapsed()),
        cpu_usec: second.map(|(u, _)| u),
        cpu_milli: cgroup_cpu_milli(first, second),
        memory_bytes: cgroup.memory_bytes(),
        members_complete: Some(complete),
        members,
    }
}

fn cgroup_cpu_milli(first: Option<(u64, Instant)>, second: Option<(u64, Instant)>) -> Option<u64> {
    match (first, second) {
        (Some((a, ta)), Some((b, tb))) if b >= a => {
            let dt = tb.saturating_duration_since(ta).as_secs_f64();
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            (dt > 0.0).then(|| ((b - a) as f64 / 1000.0 / dt).round() as u64)
        }
        _ => None,
    }
}

fn cpu_ticks(stat: &crate::process::ProcStat) -> u64 {
    stat.user_ticks().saturating_add(stat.system_ticks())
}

fn stat_start(stat: &crate::process::ProcStat) -> u64 {
    stat.start().get()
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Default)]
struct Census {
    stats: HashMap<u32, Seen>,
    children: HashMap<u32, Vec<u32>>,
    unreadable: Vec<(u32, u64)>,
    inventory: Inventory,
}

/// Read the visible procfs rows and check the environments that can carry
/// this acquisition's token.
fn census(spec: &SampleSpec<'_>) -> Census {
    let my_uid = unsafe { libc::geteuid() };
    let mut stats: HashMap<u32, Seen> = HashMap::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    // Same-user processes whose environment could not be checked, with start
    // times in clock ticks since boot.
    let mut unreadable: Vec<(u32, u64)> = Vec::new();
    // Membership totals describe observations. Failed procfs reads can hide
    // processes, so this scan is unsuitable as proof for a reaper.
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Census {
            inventory: Inventory::Unavailable,
            ..Census::default()
        };
    };
    let mut inventory = if spec.root.is_some() {
        Inventory::Observed
    } else {
        Inventory::Partial
    };
    for entry in entries {
        let Ok(entry) = entry else {
            inventory = Inventory::Partial;
            continue;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
            .and_then(crate::process::Pid::new)
        else {
            continue;
        };
        let at = Instant::now();
        let stat = match crate::process::ProcStat::read(pid) {
            Ok(stat) => stat,
            Err(error) => {
                if !crate::process::ProcStat::is_missing(&error) {
                    inventory = Inventory::Partial;
                }
                continue;
            }
        };
        let parent = stat.parent().map_or(0, crate::process::Pid::get);
        children.entry(parent).or_default().push(pid.get());
        let same_user = match entry.metadata() {
            Ok(metadata) => metadata.uid() == my_uid,
            Err(error) if crate::process::ProcStat::is_missing(&error) => false,
            Err(_) => {
                inventory = Inventory::Partial;
                false
            }
        };
        let token = match spec.acq {
            Some(_) if same_user && stat.state() != 'Z' => {
                let path = format!("/proc/{}/environ", pid.get());
                match exec_token(Path::new(&path)) {
                    Environ::Found(value) => Some(value),
                    Environ::Absent => None,
                    Environ::Unreadable => {
                        unreadable.push((pid.get(), stat_start(&stat)));
                        None
                    }
                }
            }
            _ => None,
        };
        stats.insert(pid.get(), Seen { stat, token, at });
    }

    Census {
        stats,
        children,
        unreadable,
        inventory,
    }
}

/// One pass over `/proc`.
fn scan(
    spec: &SampleSpec<'_>,
    cgroup: Option<&super::cgroup::CgroupView>,
    cutoff: Option<u64>,
) -> Scan {
    let Census {
        mut stats,
        children,
        unreadable,
        mut inventory,
    } = census(spec);
    let mut via: HashMap<u32, String> = HashMap::new();
    if let Some(acq) = spec.acq {
        for (pid, seen) in &stats {
            if seen
                .token
                .as_deref()
                .is_some_and(|token| names_acquisition(token, acq))
            {
                via.entry(*pid).or_default().push('T');
            }
        }
    }
    if let Some(root) = spec.root
        && !mark_descendants(root, &children, &mut via)
    {
        inventory = Inventory::Partial;
    }
    let cgroup_members = cgroup
        .filter(|_| spec.pids_meaningful)
        .map(|cg| mark_cgroup(cg, &stats, &mut via));
    if let Some(root) = spec.root {
        via.remove(&root);
    }
    let unreadable = count_unreadable(spec.root, cutoff, &unreadable, &via);
    let members = via
        .into_iter()
        .filter_map(|(pid, how)| {
            let seen = stats.remove(&pid)?;
            Some(((pid, seen.stat.start().get()), (seen, how)))
        })
        .collect();
    Scan {
        members,
        inventory,
        unreadable,
        cgroup_members,
    }
}

/// Add the descendants and return true if the walk completes within its limit.
fn mark_descendants(
    root: u32,
    children: &HashMap<u32, Vec<u32>>,
    via: &mut HashMap<u32, String>,
) -> bool {
    let mut stack = vec![root];
    let mut visited = HashSet::new();
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        if visited.len() > 65_536 {
            return false;
        }
        if let Some(kids) = children.get(&pid) {
            for kid in kids {
                via.entry(*kid).or_default().push('D');
                stack.push(*kid);
            }
        }
    }
    true
}

fn mark_cgroup(
    cgroup: &super::cgroup::CgroupView,
    stats: &HashMap<u32, Seen>,
    via: &mut HashMap<u32, String>,
) -> (usize, bool) {
    let inventory = cgroup.members();
    let count = inventory.pids.len();
    for pid in inventory.pids {
        if stats.contains_key(&pid) {
            via.entry(pid).or_default().push('C');
        }
    }
    (count, inventory.complete)
}

/// How many uninspectable environments could still be the hold's. Only one
/// the token could have been the proof for still matters: one that is already
/// a member (descendant or cgroup) is counted as a row, the holder is not a
/// member of itself, and one that started before the hold began cannot carry a
/// token minted by it. The cutoff sits one second before the hold's start, a
/// margin for the uptime and elapsed readings, so a process started just
/// before the hold still counts. When the hold's start is unavailable in
/// ticks, use the holder's own start if known; with neither, every candidate
/// counts.
fn count_unreadable(
    root: Option<u32>,
    cutoff: Option<u64>,
    unreadable: &[(u32, u64)],
    members: &HashMap<u32, String>,
) -> usize {
    unreadable
        .iter()
        .filter(|(pid, start)| {
            Some(*pid) != root && !members.contains_key(pid) && cutoff.is_none_or(|c| *start >= c)
        })
        .count()
}

/// The rest of a row: command line, IO, age. `None` when the PID changed
/// identity while it was being read.
#[allow(clippy::too_many_arguments)]
fn describe(
    pid: u32,
    seen: &Seen,
    via: String,
    rate: Option<u64>,
    clk: Option<NonZeroU32>,
    page_kb: Option<u64>,
    uptime: Option<Duration>,
    spec: &SampleSpec<'_>,
) -> Option<ProcRow> {
    let argv = cmdline(pid).unwrap_or_else(|| format!("[{}]", seen.stat.comm()));
    let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok();
    let field = |key: &str| {
        io.as_deref().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.trim().parse::<u64>().ok())
        })
    };
    let read_bytes = field("read_bytes:");
    let write_bytes = field("write_bytes:");
    // The identity sandwich: the stat row read in the scan must still be
    // this PID's, or the command line and IO above may be another process's.
    let again = crate::process::ProcStat::read(crate::process::Pid::new(pid)?).ok()?;
    if again.start() != seen.stat.start() {
        return None;
    }
    let ticks_duration = |ticks| clk.map(|hz| crate::process::ticks_duration(ticks, hz));
    let age_ms = uptime
        .zip(ticks_duration(stat_start(&seen.stat)))
        .map(|(up, start)| millis(up.saturating_sub(start)));
    let launched = seen
        .token
        .as_deref()
        .and_then(parse_exec)
        .map(|(acq, seq)| {
            match spec.observed {
                Some(o) if o.acq().as_str() == acq => match o.launch_record(seq) {
                    // The launch's label is its own (shortened) command line, so
                    // on the launched process itself only the activity is news;
                    // a descendant names the launch it came from.
                    Some(r) => match (is_the_launch(&argv, &r.label), r.under) {
                        (true, Some(under)) => format!("under {under}"),
                        (true, None) => "launched directly".to_owned(),
                        (false, Some(under)) => format!("from {} under {under}", r.label),
                        (false, None) => format!("from {}", r.label),
                    },
                    None => format!("cohort {seq}, label not kept"),
                },
                _ => format!("cohort {seq}"),
            }
        });
    Some(ProcRow {
        pid,
        ppid: seen.stat.parent().map_or(0, crate::process::Pid::get),
        via,
        cpu_milli: rate,
        cpu_ms: ticks_duration(cpu_ticks(&seen.stat)).map(millis),
        rss_kb: page_kb
            .zip(seen.stat.rss_pages())
            .map(|(kb, pages)| pages.saturating_mul(kb)),
        age_ms,
        state: seen.stat.state(),
        read_bytes,
        write_bytes,
        launched,
        argv,
    })
}

/// Whether a process's command line is the launch a cohort label names. The
/// label (`spawn::launch_label`) is the program's file name and its first
/// few arguments, so the row's argv with its program shortened the same way
/// starts with it. An exec'd wrapper or a forked child does not match and is
/// shown as coming from the launch.
fn is_the_launch(argv: &str, label: &str) -> bool {
    let (program, rest) = argv.split_once(' ').unwrap_or((argv, ""));
    let name = program.rsplit('/').next().unwrap_or(program);
    let shortened = if rest.is_empty() {
        name.to_owned()
    } else {
        format!("{name} {rest}")
    };
    !label.is_empty() && shortened.starts_with(label)
}

#[derive(Debug, PartialEq, Eq)]
enum Environ {
    Found(String),
    Absent,
    Unreadable,
}

/// Whether a process carries a launch token of acquisition `acq`, wherever it
/// was adopted: the evidence that spares it from the stray reap and lets a hard
/// kill signal it. The listing's read cap does not apply, because a token
/// behind a large environment would leave the hold's own work unprotected. An
/// unreadable environment proves nothing.
pub(crate) fn carries_acquisition(pid: u32, acq: &str) -> bool {
    let path = format!("/proc/{pid}/environ");
    crate::process::environ_value(Path::new(&path), EXEC_ENV, None)
        .ok()
        .and_then(|entry| entry.value)
        .is_some_and(|value| {
            std::str::from_utf8(&value).is_ok_and(|value| names_acquisition(value, acq))
        })
}

/// A cut block without a complete marker counts as uninspectable.
fn exec_token(path: &Path) -> Environ {
    let Ok(entry) = crate::process::environ_value(path, EXEC_ENV, Some(MAX_ENVIRON)) else {
        return Environ::Unreadable;
    };
    match entry.value {
        Some(value) => String::from_utf8(value).map_or(Environ::Unreadable, Environ::Found),
        None if entry.truncated => Environ::Unreadable,
        None => Environ::Absent,
    }
}

fn cmdline(pid: u32) -> Option<String> {
    let file = std::fs::File::open(format!("/proc/{pid}/cmdline")).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_CMDLINE).read_to_end(&mut buf).ok()?;
    if buf.is_empty() {
        return None;
    }
    // Rendered as a launch label is, so `is_the_launch` can compare them, and
    // so a row shows no credential the label hides.
    let text = crate::history::diagnostic_cmdline(&buf);
    Some(sanitize(&text).chars().take(MAX_COMMAND_CHARS).collect())
}

fn page_size_kb() -> Option<u64> {
    // SAFETY: constant selector.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size)
        .ok()
        .map(|bytes| bytes / 1024)
        .filter(|kb| *kb != 0)
}

/// The holder's PID as its own `/proc` numbers it, and whether that agrees
/// with `getpid` - when it does not, `/proc` belongs to another PID namespace
/// and its numbers are shown to nobody. The start from the same row gives the
/// unreadable count a cutoff even when the tick rate or uptime is unknown.
fn holder_view() -> (Option<u32>, bool, Option<u64>) {
    let own = std::process::id();
    match crate::process::ProcStat::read_self() {
        Ok(stat) => {
            let seen = stat.identity().pid().get();
            (Some(seen), seen == own, Some(stat_start(&stat)))
        }
        // Without /proc/self, getpid() may name someone else in this mount.
        // The token can still identify members without a descendant root.
        Err(_) => (None, false, None),
    }
}

/// The holder-side collector: single-flight, rate-limited, cached.
pub(crate) struct Collector {
    observed: Arc<Observed>,
    cache: Mutex<Option<(SampleView, Instant)>>,
    busy: AtomicBool,
    last_start: Mutex<Option<Instant>>,
}

impl Collector {
    pub(crate) fn new(observed: Arc<Observed>) -> Self {
        Self {
            observed,
            cache: Mutex::new(None),
            busy: AtomicBool::new(false),
            last_start: Mutex::new(None),
        }
    }

    /// Start a collection on its own thread unless one is running or one
    /// started less than [`MIN_REFRESH`] ago. Never blocks.
    pub(crate) fn kick(self: &Arc<Self>) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let mut last = self
                .last_start
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last.is_some_and(|t| t.elapsed() < MIN_REFRESH) {
                self.busy.store(false, Ordering::Release);
                return;
            }
            *last = Some(Instant::now());
        }
        let me = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("brokkr-lock-collector".into())
            .spawn(move || {
                let (root, meaningful, began_ticks) = holder_view();
                let acq = me.observed.acq().as_str().to_owned();
                let view = sample(&SampleSpec {
                    acq: Some(&acq),
                    root,
                    pids_meaningful: meaningful,
                    observed: Some(&me.observed),
                    began_ticks,
                });
                *me.cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some((view, Instant::now()));
                me.busy.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }

    pub(crate) fn collecting(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// The latest sample with its age filled in, without waiting.
    pub(crate) fn cached(&self) -> Option<SampleView> {
        let cache = self.cache.try_lock().ok()?;
        let (view, at) = cache.as_ref()?;
        let mut view = view.clone();
        view.age_ms = millis(at.elapsed());
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_collector_requires_a_complete_first_marker() {
        let dir = crate::test_scratch::SCRATCH.dir("lock_collector", "environ_cap");
        let path = dir.join("environ");
        let tail = b"\0BROKKR_EXEC=hold.7";
        let mut block = vec![b'x'; usize::try_from(MAX_ENVIRON).unwrap() - tail.len()];
        block.extend_from_slice(tail);
        std::fs::write(&path, &block).unwrap();
        assert_eq!(exec_token(&path), Environ::Found("hold.7".to_owned()));

        block.extend_from_slice(b"8\0");
        std::fs::write(&path, &block).unwrap();
        assert_eq!(exec_token(&path), Environ::Unreadable);

        std::fs::write(&path, b"BROKKR_EXEC=\xff\0BROKKR_EXEC=hold.7\0").unwrap();
        assert_eq!(exec_token(&path), Environ::Unreadable);
    }

    #[test]
    fn rates_use_the_supplied_tick_rate_and_require_a_comparable_reading() {
        let at = Instant::now();
        let before = CpuReading {
            ticks: 12,
            token: Some("hold.1".into()),
            at,
        };
        let mut after = Seen {
            stat: crate::process::ProcStat::parse(
                "101 (worker) S 1 1 1 0 0 0 0 0 0 0 22 10 0 0 0 0 1 0 5 0 0",
            )
            .unwrap(),
            token: before.token.clone(),
            at: at + Duration::from_secs(2),
        };
        assert_eq!(before.rate_for(&after, 50), Some(200));
        assert_eq!(before.rate_for(&after, 100), Some(100));
        after.at = at;
        assert_eq!(before.rate_for(&after, 50), None);
        after.at = at + Duration::from_secs(2);
        after.token = Some("hold.2".into());
        assert_eq!(before.rate_for(&after, 50), None);
    }

    /// The launched process matches its own label (program shortened to its
    /// file name, first arguments); a child it started does not.
    #[test]
    fn the_launch_is_told_from_its_children() {
        let label = "all-e54d --skip tier2:: --skip";
        assert!(is_the_launch(
            "/target/debug/out/all-e54d --skip tier2:: --skip tier3:: --test-threads=2",
            label
        ));
        assert!(!is_the_launch(
            "/target/debug/pbfhogg add-locations-to-ways in.pbf -o out.pbf",
            label
        ));
        assert!(is_the_launch("/usr/bin/sleep", "sleep"));
        assert!(!is_the_launch("/usr/bin/sleep", ""));
    }

    /// Quoting and redaction render a row and its launch label alike.
    #[test]
    fn a_redacted_launch_still_matches_its_label() {
        let row = crate::history::diagnostic_cmdline(
            b"/opt/tool\0--token\0first second\0two words\0tail\0",
        );
        assert!(!row.contains("first"), "{row}");
        let label = ["tool", "--token", "first second", "two words"].map(str::to_owned);
        assert!(
            is_the_launch(&row, &crate::history::diagnostic_argv(&label)),
            "{row}"
        );
    }

    /// A child stamped with a token is found by the token scan even though the
    /// sample is rooted somewhere that is not its ancestor.
    #[test]
    fn a_token_carrier_is_observed_and_rated() {
        let acq = "fedcba9876543210fedcba9876543210";
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .env(EXEC_ENV, format!("{acq}.7"))
            .spawn()
            .unwrap();
        // Wait until the exec has happened and the environment is visible.
        let deadline = Instant::now() + Duration::from_secs(5);
        let path = format!("/proc/{}/environ", child.id());
        while !matches!(exec_token(Path::new(&path)), Environ::Found(_))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(carries_acquisition(child.id(), acq));
        assert!(!carries_acquisition(
            child.id(),
            "0123456789abcdef0123456789abcdef"
        ));
        let view = sample(&SampleSpec {
            acq: Some(acq),
            // No such process: nothing is a descendant, so only the token
            // can have found the child.
            root: Some(u32::MAX),
            pids_meaningful: true,
            observed: None,
            began_ticks: None,
        });
        child.kill().ok();
        child.wait().ok();
        let row = view.rows.iter().find(|r| r.pid == child.id()).unwrap();
        assert_eq!(row.via, "T", "{row:?}");
        assert_eq!(row.launched.as_deref(), Some("cohort 7"));
        assert!(row.argv.starts_with("sleep 5"), "{row:?}");
        assert!(
            row.cpu_milli.is_some(),
            "present in both scans with the same token"
        );
    }

    #[test]
    fn descendants_of_the_root_are_observed_without_a_token() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let view = sample(&SampleSpec {
            acq: None,
            root: Some(std::process::id()),
            pids_meaningful: true,
            observed: None,
            began_ticks: None,
        });
        child.kill().ok();
        child.wait().ok();
        let row = view.rows.iter().find(|r| r.pid == child.id()).unwrap();
        assert!(row.via.contains('D'));
    }
}
