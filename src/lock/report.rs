//! The holder report: what `brokkr lock` shows beyond the legacy status
//! fields, its wire extension, and the one renderer both the socket path and
//! the reader-side fallback use.
//!
//! # Wire
//!
//! The extension rides the existing `status` reply as `x1.*` lines after the
//! legacy keys, which keep their exact names and meanings (`cpu_secs` is the
//! holder's own CPU, `child` a yes/no, `progress` run/total), so an older
//! client decodes a newer holder unchanged: it ignores unknown keys. The
//! extension's encoded size is bounded well under the 64 KiB an older client
//! accepts. Fields within a line are tab-separated; every text value is
//! sanitized of control characters first, so no escaping is needed. A newer
//! client that cannot parse the extension drops it and renders the legacy
//! status alone.
//!
//! # Meaning
//!
//! Every figure is an observation. The wire has more of them than the
//! renderer prints: it leaves out the scan interval, the unreadable count and
//! the cgroup's name, rate, memory and members.
//!
//! - process rows are the holder's descendants, every process carrying this
//!   acquisition's `BROKKR_EXEC` token, and members of the hold's cgroup;
//!   "observed", never "all" - a process that cleared its environment, made it
//!   unreadable, or runs in a daemon the hold merely talks to is not in them;
//! - a row's CPU rate comes from two scans about a quarter second apart and is
//!   given only when the same process carried the same token in both;
//! - the summed RSS is the sum of per-process RSS, shared pages counted once
//!   per process; IO counters include children the process has waited for;
//! - "unreadable" counts environments that could not be inspected, excluding
//!   the holder and processes already matched to the hold. The start-time cutoff
//!   allows a one-second margin before the hold. It falls back to the holder's
//!   start time when known, or counts candidates of any age otherwise;
//! - rows are a forest: a process precedes the ones it started, whose commands
//!   are indented beneath it; a row whose parent is not among the rows is a root;
//! - the cgroup line includes resources charged to the hold's cgroup since
//!   entry and a bounded observation of its membership.

use super::observe::{clip, sanitize};
use crate::output::table::{Align, cut, table};

/// `write!` into a `String`, which cannot fail.
macro_rules! put {
    ($dst:expr, $($arg:tt)*) => {
        $dst.push_str(&format!($($arg)*))
    };
}

/// `writeln!` into a `String`, which cannot fail.
macro_rules! putln {
    ($dst:expr, $($arg:tt)*) => {{
        $dst.push_str(&format!($($arg)*));
        $dst.push('\n');
    }};
}

/// The extension's version key.
pub(crate) const VERSION_KEY: &str = "x1";
const ACTS: &str = "x1.acts";
const ACTS_OMITTED: &str = "x1.acts_omitted";
const ACT: &str = "x1.act";
const NARRATION: &str = "x1.narration";
const MARKER: &str = "x1.marker";
const COLLECTING: &str = "x1.collecting";
const SAMPLE: &str = "x1.sample";
const SAMPLE_FACTS: &str = "x1.sample_facts";
const PROC: &str = "x1.proc";
const CGROUP: &str = "x1.cgroup";
const CGROUP_MEMBERS_COMPLETE: &str = "x1.cgroup_members_complete";
const PROC_INVENTORY: &str = "x1.proc_inventory";
const RSS_MISSING: &str = "x1.rss_missing";
const PROC_COHORT: &str = "x1.proc_cohort";
const PROC_RSS_MISSING: &str = "x1.proc_rss_missing";

brokkr_policy::declare! {
    pub(crate) REPORT_POLICIES in "src/lock/report.rs" {
        /// Most bytes the extension may add to a reply.
        const EXT_BUDGET: Bytes(usize) = 24 * 1024;
        "Lock status extension cap";
        /// The same process rows fit with or without the holder's activity lines.
        const PROCESS_BUDGET: Bytes(usize) = 16 * 1024;
        "Lock status process row budget";
        const ACTIVITY_BUDGET: Bytes(usize) = EXT_BUDGET - PROCESS_BUDGET - RESERVE;
        "Lock status activity row budget";
        /// Most activity rows sent.
        const MAX_ACTIVITY_ROWS: Count(usize) = 64;
        "Lock status activity row cap";
        /// Bytes kept free for the fixed sample header, cgroup line and omission
        /// counts. Every text field is clipped to 200 chars (at most 800 bytes), so
        /// these lines stay well inside it.
        const RESERVE: Bytes(usize) = 2048;
        "Lock status extension reserved space";
        const MAX_ACTIVITY_DEPTH: Count(usize) = 12;
        "Lock status activity depth cap";
        /// `brokkr lock` asks again for a sample older than this, and says how
        /// old one is that it still has to print.
        pub(crate) const STATUS_MAX_AGE_MS: Milliseconds(u64) = 2_000;
        "Maximum age of a cached lock status sample";
        const MAX_LAUNCH_CHARS: Chars(usize) = 32;
        "Lock status launch column width on a terminal";
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Extension {
    /// `None` when the holder's activity table was busy at the instant asked.
    pub(crate) activities: Option<Vec<ActivityRow>>,
    /// Open activities left out to keep the reply bounded.
    pub(crate) activities_omitted: usize,
    pub(crate) narration: Option<(String, u64)>,
    pub(crate) marker: Option<(String, u64)>,
    pub(crate) sample: Option<SampleView>,
    /// A fresh process sample was being collected when the reply was built.
    pub(crate) collecting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ActivityRow {
    pub(crate) id: u64,
    pub(crate) parent: Option<u64>,
    pub(crate) elapsed_ms: u64,
    pub(crate) progress: Option<(u64, u64)>,
    pub(crate) label: String,
    pub(crate) narration: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SampleView {
    pub(crate) age_ms: u64,
    pub(crate) interval_ms: u64,
    /// The PIDs mean the same thing to the holder's `/proc` as to the
    /// holder itself (its procfs numbers its own namespace).
    pub(crate) pids_meaningful: bool,
    pub(crate) inventory: Inventory,
    pub(crate) observed: usize,
    pub(crate) omitted: usize,
    pub(crate) unreadable: usize,
    /// Sum of the rows' sampled CPU rates, in thousandths of a core, over every
    /// observed process (omitted rows included).
    pub(crate) cpu_milli_total: u64,
    pub(crate) rss_kb_total: u64,
    /// Observed processes whose RSS is unavailable, including omitted rows.
    pub(crate) rss_missing: usize,
    /// Counts made before clipping. Absent from legacy samples.
    pub(crate) counts: Option<SampleCounts>,
    pub(crate) rows: Vec<ProcRow>,
    pub(crate) cgroup: Option<CgroupRow>,
}

/// Coverage of the visible procfs scan. Even a scan that finishes can miss
/// processes hidden by the mount, namespaces, or mutable membership evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Inventory {
    #[default]
    Observed,
    Partial,
    Unavailable,
}

impl Inventory {
    fn wire(self) -> Option<&'static str> {
        match self {
            Self::Observed => None,
            Self::Partial => Some("partial"),
            Self::Unavailable => Some("unavailable"),
        }
    }

    fn decode(value: &str) -> Option<Self> {
        match value {
            "partial" => Some(Self::Partial),
            "unavailable" => Some(Self::Unavailable),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SampleCounts {
    pub(crate) zombies: usize,
    pub(crate) cpu_rated: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProcRow {
    pub(crate) pid: u32,
    pub(crate) ppid: u32,
    /// How it was found: `T` token, `D` descendant, `C` cgroup member.
    pub(crate) via: String,
    pub(crate) cpu_milli: Option<u64>,
    pub(crate) cpu_ms: Option<u64>,
    pub(crate) rss_kb: Option<u64>,
    pub(crate) age_ms: Option<u64>,
    pub(crate) state: char,
    pub(crate) read_bytes: Option<u64>,
    pub(crate) write_bytes: Option<u64>,
    pub(crate) cohort: Option<u64>,
    pub(crate) launched: Option<String>,
    pub(crate) argv: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CgroupRow {
    pub(crate) name: String,
    pub(crate) since_entry_ms: u64,
    pub(crate) cpu_usec: Option<u64>,
    pub(crate) cpu_milli: Option<u64>,
    pub(crate) memory_bytes: Option<u64>,
    pub(crate) members: usize,
    /// Absent when the holder predates membership completeness reporting.
    pub(crate) members_complete: Option<bool>,
}

fn opt(value: Option<u64>) -> String {
    value.map(|v| v.to_string()).unwrap_or_default()
}

fn text(value: &str) -> String {
    sanitize(value)
}

impl SampleView {
    /// Keep only the rows that fit in either the local or the socket report.
    pub(crate) fn bound_rows(&mut self) {
        let kept = self.wire_rows().count();
        if kept < self.rows.len() {
            self.omitted += self.rows.len() - kept;
            self.rows.truncate(kept);
            self.rows.shrink_to_fit();
        }
    }

    fn wire_rows(&self) -> impl Iterator<Item = String> + '_ {
        let mut remaining = PROCESS_BUDGET;
        self.rows.iter().map(proc_line).take_while(move |line| {
            if line.len() > remaining {
                return false;
            }
            remaining -= line.len();
            true
        })
    }
}

fn proc_line(r: &ProcRow) -> String {
    // Legacy decoders require numbers in the CPU time, RSS and age columns.
    // Additive availability fields qualify their zeroes for newer readers.
    let mut line = format!(
        "{PROC}={}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        r.pid,
        r.ppid,
        text(&r.via),
        opt(r.cpu_milli),
        r.cpu_ms.unwrap_or_default(),
        r.rss_kb.unwrap_or_default(),
        r.age_ms.unwrap_or_default(),
        if r.state.is_control() { '?' } else { r.state },
        opt(r.read_bytes),
        opt(r.write_bytes),
        text(r.launched.as_deref().unwrap_or("")),
        text(&r.argv),
    );
    if let Some(seq) = r.cohort {
        putln!(line, "{PROC_COHORT}={seq}");
    }
    if r.rss_kb.is_none() {
        putln!(line, "{PROC_RSS_MISSING}={}", r.pid);
    }
    line
}

impl Extension {
    /// Encode as `x1.*` lines, bounded by [`EXT_BUDGET`].
    pub(crate) fn encode(&self) -> String {
        let mut out = format!("{VERSION_KEY}=1\n");
        if self.collecting {
            putln!(out, "{COLLECTING}=1");
        }
        let fits = |out: &str, line: &str| out.len() + line.len() <= ACTIVITY_BUDGET;
        if let Some((n, age)) = &self.narration {
            let line = format!("{NARRATION}={age}\t{}\n", text(n));
            if fits(&out, &line) {
                out.push_str(&line);
            }
        }
        if let Some((m, age)) = &self.marker {
            let line = format!("{MARKER}={age}\t{}\n", text(m));
            if fits(&out, &line) {
                out.push_str(&line);
            }
        }
        match &self.activities {
            None => {
                putln!(out, "{ACTS}=busy");
            }
            Some(rows) => {
                let mut omitted =
                    self.activities_omitted + rows.len().saturating_sub(MAX_ACTIVITY_ROWS);
                for a in rows.iter().take(MAX_ACTIVITY_ROWS) {
                    let (done, total) =
                        a.progress.map_or((None, None), |(d, t)| (Some(d), Some(t)));
                    let line = format!(
                        "{ACT}={}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                        a.id,
                        opt(a.parent),
                        a.elapsed_ms,
                        opt(done),
                        opt(total),
                        text(&a.label),
                        text(a.narration.as_deref().unwrap_or("")),
                    );
                    if fits(&out, &line) {
                        out.push_str(&line);
                    } else {
                        omitted += 1;
                    }
                }
                if omitted > 0 {
                    putln!(out, "{ACTS_OMITTED}={omitted}");
                }
            }
        }
        if let Some(s) = &self.sample {
            Self::encode_sample(&mut out, s);
        }
        out
    }

    /// Append the sample header, rows within their byte budget and the cgroup.
    fn encode_sample(out: &mut String, s: &SampleView) {
        let rows: Vec<_> = s.wire_rows().collect();
        let omitted = s.omitted + (s.rows.len() - rows.len());
        putln!(
            out,
            "{SAMPLE}={}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            s.age_ms,
            s.interval_ms,
            u8::from(s.pids_meaningful),
            s.observed,
            omitted,
            s.unreadable,
            s.cpu_milli_total,
            s.rss_kb_total,
        );
        if let Some(inventory) = s.inventory.wire() {
            putln!(out, "{PROC_INVENTORY}={inventory}");
        }
        if s.rss_missing > 0 {
            putln!(out, "{RSS_MISSING}={}", s.rss_missing);
        }
        if let Some(counts) = s.counts {
            // Keep the existing numeric columns readable by x1 clients.
            // CPU time and age availability each apply to the entire sample.
            putln!(
                out,
                "{SAMPLE_FACTS}={}\t{}\t{}\t{}\t{}",
                counts.zombies,
                counts.cpu_rated,
                u8::from(s.rows.first().is_some_and(|r| r.cpu_ms.is_some())),
                u8::from(s.rows.first().is_some_and(|r| r.age_ms.is_some())),
                u8::from(s.cgroup.as_ref().is_some_and(|c| c.cpu_usec.is_some())),
            );
        }
        for row in rows {
            out.push_str(&row);
        }
        if let Some(c) = &s.cgroup {
            putln!(
                out,
                "{CGROUP}={}\t{}\t{}\t{}\t{}\t{}",
                clip(&c.name),
                c.since_entry_ms,
                c.cpu_usec.unwrap_or_default(),
                opt(c.cpu_milli),
                opt(c.memory_bytes),
                c.members,
            );
            if let Some(complete) = c.members_complete {
                putln!(out, "{CGROUP_MEMBERS_COMPLETE}={}", u8::from(complete));
            }
        }
    }

    /// Decode the `x1.*` lines of a reply. `None` when there is no extension
    /// or any extension line is malformed - the caller then renders the legacy
    /// status alone.
    pub(crate) fn decode<'a>(lines: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut ext = Self::default();
        let mut seen_version = false;
        let mut activities = Vec::new();
        let mut activities_busy = false;
        let mut rows: Vec<ProcRow> = Vec::new();
        let mut cgroup = None;
        let mut cgroup_members_complete = None;
        let mut sample_facts = None;
        let mut inventory = None;
        let mut rss_missing = None;
        let mut proc_rss_missing = std::collections::HashSet::<u32>::new();
        let mut bytes = 0;
        for line in lines {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key != VERSION_KEY && !key.starts_with("x1.") {
                continue;
            }
            bytes += line.len() + 1;
            if bytes > EXT_BUDGET {
                return None;
            }
            if key == VERSION_KEY {
                seen_version = value == "1";
                continue;
            }
            let parts = || value.splitn(13, '\t').collect::<Vec<_>>();
            match key {
                ACTS => activities_busy = true,
                ACTS_OMITTED => ext.activities_omitted = num(value)?,
                ACT => activities.push(decode_activity(&parts())?),
                NARRATION => ext.narration = Some(decode_aged(&parts())?),
                MARKER => ext.marker = Some(decode_aged(&parts())?),
                COLLECTING => ext.collecting = value == "1",
                SAMPLE => ext.sample = Some(decode_sample(&parts())?),
                SAMPLE_FACTS => sample_facts = Some(decode_sample_facts(&parts())?),
                PROC => rows.push(decode_proc(&parts())?),
                PROC_COHORT => {
                    rows.last_mut()?.cohort = Some(num(value)?);
                }
                CGROUP => cgroup = Some(decode_cgroup(&parts())?),
                CGROUP_MEMBERS_COMPLETE => cgroup_members_complete = Some(decode_flag(value)?),
                PROC_INVENTORY => inventory = Some(Inventory::decode(value)?),
                RSS_MISSING => rss_missing = Some(num(value)?),
                PROC_RSS_MISSING => {
                    proc_rss_missing.insert(num(value)?);
                }
                _ => {}
            }
        }
        if !seen_version {
            return None;
        }
        ext.activities = (!activities_busy).then_some(activities);
        if let Some(complete) = cgroup_members_complete {
            cgroup.as_mut()?.members_complete = Some(complete);
        }
        if let Some(sample) = ext.sample.as_mut() {
            sample.inventory = inventory.unwrap_or_default();
            sample.rss_missing = rss_missing.unwrap_or_default();
            for row in &mut rows {
                if proc_rss_missing.contains(&row.pid) {
                    row.rss_kb = None;
                }
            }
            if let Some((counts, cpu_known, age_known, cgroup_cpu_known)) = sample_facts {
                sample.counts = Some(counts);
                for row in &mut rows {
                    row.cpu_ms = row.cpu_ms.filter(|_| cpu_known);
                    row.age_ms = row.age_ms.filter(|_| age_known);
                }
                if let Some(cgroup) = cgroup.as_mut() {
                    cgroup.cpu_usec = cgroup.cpu_usec.filter(|_| cgroup_cpu_known);
                }
            }
            sample.rows = rows;
            sample.cgroup = cgroup;
        } else if !rows.is_empty()
            || cgroup.is_some()
            || sample_facts.is_some()
            || inventory.is_some()
            || rss_missing.is_some()
            || !proc_rss_missing.is_empty()
        {
            return None;
        }
        Some(ext)
    }
}

fn num<T: std::str::FromStr>(value: &str) -> Option<T> {
    value.parse().ok()
}

fn opt_num(value: &str) -> Option<Option<u64>> {
    if value.is_empty() {
        Some(None)
    } else {
        value.parse().ok().map(Some)
    }
}

fn non_empty(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn decode_activity(p: &[&str]) -> Option<ActivityRow> {
    if p.len() != 7 {
        return None;
    }
    let done = opt_num(p[3])?;
    let total = opt_num(p[4])?;
    Some(ActivityRow {
        id: num(p[0])?,
        parent: opt_num(p[1])?,
        elapsed_ms: num(p[2])?,
        progress: done.zip(total),
        label: p[5].to_owned(),
        narration: non_empty(p[6]),
    })
}

fn decode_aged(p: &[&str]) -> Option<(String, u64)> {
    if p.len() != 2 {
        return None;
    }
    Some((p[1].to_owned(), num(p[0])?))
}

fn decode_sample(p: &[&str]) -> Option<SampleView> {
    if p.len() != 8 {
        return None;
    }
    Some(SampleView {
        age_ms: num(p[0])?,
        interval_ms: num(p[1])?,
        pids_meaningful: p[2] == "1",
        inventory: Inventory::Observed,
        observed: num(p[3])?,
        omitted: num(p[4])?,
        unreadable: num(p[5])?,
        cpu_milli_total: num(p[6])?,
        rss_kb_total: num(p[7])?,
        rss_missing: 0,
        counts: None,
        rows: Vec::new(),
        cgroup: None,
    })
}

fn decode_sample_facts(p: &[&str]) -> Option<(SampleCounts, bool, bool, bool)> {
    let &[zombies, cpu_rated, cpu_known, age_known, cgroup_cpu_known] = p else {
        return None;
    };
    Some((
        SampleCounts {
            zombies: num(zombies)?,
            cpu_rated: num(cpu_rated)?,
        },
        decode_flag(cpu_known)?,
        decode_flag(age_known)?,
        decode_flag(cgroup_cpu_known)?,
    ))
}

fn decode_flag(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn decode_proc(p: &[&str]) -> Option<ProcRow> {
    if p.len() != 12 {
        return None;
    }
    Some(ProcRow {
        pid: num(p[0])?,
        ppid: num(p[1])?,
        via: p[2].to_owned(),
        cpu_milli: opt_num(p[3])?,
        cpu_ms: Some(num(p[4])?),
        rss_kb: Some(num(p[5])?),
        age_ms: Some(num(p[6])?),
        state: p[7].chars().next().unwrap_or('?'),
        read_bytes: opt_num(p[8])?,
        write_bytes: opt_num(p[9])?,
        cohort: None,
        launched: non_empty(p[10]),
        argv: p[11].to_owned(),
    })
}

fn decode_cgroup(p: &[&str]) -> Option<CgroupRow> {
    if p.len() != 6 {
        return None;
    }
    Some(CgroupRow {
        name: p[0].to_owned(),
        since_entry_ms: num(p[1])?,
        cpu_usec: Some(num(p[2])?),
        cpu_milli: opt_num(p[3])?,
        memory_bytes: opt_num(p[4])?,
        members: num(p[5])?,
        members_complete: None,
    })
}

// ---------------------------------------------------------------------------
// Rendering.
// ---------------------------------------------------------------------------

fn dur_ms(ms: u64) -> String {
    crate::output::format_duration(std::time::Duration::from_millis(ms))
}

fn observed_duration(ms: Option<u64>) -> String {
    ms.map_or_else(|| "n/a".into(), dur_ms)
}

/// Thousandths of a core as `"1.25"`.
fn cores(milli: u64) -> String {
    format!("{:.2}", milli as f64 / 1000.0)
}

fn bytes(n: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let f = n as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.0} MB", f / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", f / 1024.0)
    }
}

/// The holder's CPU rate and memory, for a bare `brokkr lock`. Empty without a
/// sample that saw a process.
pub(crate) fn brief_load(ext: &Extension) -> Vec<String> {
    let Some(sample) = ext
        .sample
        .as_ref()
        .filter(|s| s.inventory != Inventory::Unavailable && s.observed > 0)
    else {
        return Vec::new();
    };
    let mut facts = load_facts(sample);
    facts.extend(sample_age(sample));
    facts
}

/// The holder's outermost activities, for a bare `brokkr lock`.
pub(crate) fn brief_activities(ext: &Extension) -> Vec<String> {
    let rows = ext.activities.as_deref().unwrap_or_default();
    let ids: std::collections::HashSet<u64> = rows.iter().map(|a| a.id).collect();
    let outermost: Vec<ActivityRow> = rows
        .iter()
        .filter(|a| a.parent.is_none_or(|parent| !ids.contains(&parent)))
        .cloned()
        .collect();
    let mut out = Vec::new();
    render_activities(&outermost, &mut out);
    out
}

/// What the holder is doing and its last marker, then the process table.
/// Shared by the socket path and the reader-side fallback. `width` is the
/// terminal's, which the tables are cut to.
pub(crate) fn render(ext: &Extension, show_pids: bool, width: Option<usize>) -> Vec<String> {
    let mut out = Vec::new();
    let hidden = match &ext.activities {
        None => {
            out.push("activities: the holder was busy updating them; ask again".into());
            0
        }
        Some(rows) => render_activities(rows, &mut out),
    };
    let omitted = ext.activities_omitted.saturating_add(hidden);
    if omitted > 0 {
        out.push(format!(
            "       ... and {omitted} more activities not shown"
        ));
    }
    if let Some((text, age)) = &ext.narration
        && ext
            .activities
            .as_ref()
            .is_none_or(|r| r.iter().all(|a| a.narration.is_none()))
    {
        out.push(format!("last status: {text} ({} ago)", dur_ms(*age)));
    }
    if let Some((name, age)) = &ext.marker {
        out.push(format!("last marker: {name} ({} ago)", dur_ms(*age)));
    }
    for line in &mut out {
        line.insert_str(0, "  ");
    }
    match &ext.sample {
        Some(sample) => {
            out.push(String::new());
            render_sample(sample, show_pids, width, &mut out);
        }
        None if ext.collecting => {
            out.push(String::new());
            out.push("processes: the first sample is still being collected; ask again".into());
        }
        None => {}
    }
    out
}

fn render_activities(rows: &[ActivityRow], out: &mut Vec<String>) -> usize {
    // Depth-first from the roots, in id order (opening order).
    let mut sorted: Vec<&ActivityRow> = rows.iter().collect();
    sorted.sort_by_key(|a| a.id);
    let ids: std::collections::HashSet<u64> = sorted.iter().map(|a| a.id).collect();
    fn walk(
        parent: Option<u64>,
        depth: usize,
        rows: &[&ActivityRow],
        ids: &std::collections::HashSet<u64>,
        out: &mut Vec<String>,
    ) {
        if depth > MAX_ACTIVITY_DEPTH {
            return;
        }
        for a in rows.iter().filter(|a| {
            a.parent == parent || (parent.is_none() && a.parent.is_some_and(|p| !ids.contains(&p)))
        }) {
            let mut line = format!(
                "{}{} ({})",
                "  ".repeat(depth),
                a.label,
                dur_ms(a.elapsed_ms)
            );
            if let Some((done, total)) = a.progress {
                put!(line, ", {done}/{total}");
            }
            if let Some(n) = a.narration.as_ref().filter(|n| **n != a.label) {
                put!(line, " - {n}");
            }
            out.push(if depth == 0 {
                format!("doing: {line}")
            } else {
                format!("       {line}")
            });
            walk(Some(a.id), depth + 1, rows, ids, out);
        }
    }
    let before = out.len();
    walk(None, 0, &sorted, &ids, out);
    rows.len().saturating_sub(out.len() - before)
}

/// Rows as a forest, a process before the processes it started. Rows come in
/// the sender's order (busiest first) and keep it among siblings and roots, so
/// the result is deterministic. A row whose parent is not among the rows -
/// reparented, left out by the size bound, or never observed - is a root. The
/// PID and PPID are both from the holder's one procfs, so the relation holds
/// even when the numbers are not shown.
fn tree_order<'a>(rows: &[&'a ProcRow]) -> Vec<(&'a ProcRow, usize)> {
    let pids: std::collections::HashSet<u32> = rows.iter().map(|r| r.pid).collect();
    let mut kids: std::collections::HashMap<u32, Vec<usize>> = std::collections::HashMap::new();
    let mut roots = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        if r.ppid != r.pid && pids.contains(&r.ppid) {
            kids.entry(r.ppid).or_default().push(i);
        } else {
            roots.push(i);
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut seen = vec![false; rows.len()];
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        if std::mem::replace(&mut seen[i], true) {
            continue;
        }
        out.push((rows[i], depth));
        if let Some(k) = kids.get(&rows[i].pid) {
            stack.extend(k.iter().rev().map(|c| (*c, depth + 1)));
        }
    }
    // A parent cycle (PID reuse between the two scans) leaves rows unreached
    // from any root; show them rather than drop them.
    for (i, r) in rows.iter().enumerate() {
        if !seen[i] {
            out.push((r, 0));
        }
    }
    out
}

/// The summed CPU rate and RSS of a sample that observed a process.
fn load_facts(s: &SampleView) -> Vec<String> {
    let rate = match s.counts {
        Some(counts) if counts.cpu_rated == 0 => "CPU rate n/a".into(),
        Some(counts) if counts.cpu_rated < s.observed => format!(
            "{} cores ({}/{} CPU rates available)",
            cores(s.cpu_milli_total),
            counts.cpu_rated,
            s.observed,
        ),
        _ => format!("{} cores", cores(s.cpu_milli_total)),
    };
    let rss = bytes(s.rss_kb_total.saturating_mul(1024));
    let memory = if s.rss_missing >= s.observed {
        "RSS n/a".into()
    } else if s.rss_missing > 0 {
        format!(
            "RSS {rss} ({}/{} RSS values available)",
            s.observed - s.rss_missing,
            s.observed
        )
    } else {
        format!("RSS {rss}")
    };
    vec![rate, memory]
}

/// How old a sample is, once it is too old to pass for current.
fn sample_age(s: &SampleView) -> Option<String> {
    (s.age_ms > STATUS_MAX_AGE_MS).then(|| format!("sampled {} ago", dur_ms(s.age_ms)))
}

/// The totals, with a note for each thing that makes them less than whole.
fn sample_heading(s: &SampleView, zombies: usize) -> String {
    let mut facts = if s.inventory == Inventory::Unavailable {
        vec!["procfs unavailable".to_owned()]
    } else if s.observed == 0 {
        vec!["none observed".to_owned()]
    } else {
        load_facts(s)
    };
    if let Some(cgroup) = &s.cgroup {
        facts.push(format!(
            "hold CPU {}",
            observed_duration(cgroup.cpu_usec.map(|us| us / 1000))
        ));
    }
    if s.inventory == Inventory::Partial {
        facts.push("procfs scan incomplete".into());
    }
    if zombies > 0 {
        facts.push(format!("{zombies} exited awaiting reap"));
    }
    facts.extend(sample_age(s));
    format!("processes: {}", facts.join(", "))
}

fn render_sample(s: &SampleView, show_pids: bool, width: Option<usize>, out: &mut Vec<String>) {
    // An exited child its parent has not reaped yet has no memory, no CPU
    // rate and no command line: a row for it is noise, a count is enough.
    let kept_zombies = s.rows.iter().filter(|r| r.state == 'Z').count();
    let zombies = s.counts.map_or(kept_zombies, |counts| counts.zombies);
    out.push(sample_heading(s, zombies));
    if s.inventory == Inventory::Unavailable {
        return;
    }
    let pids = show_pids && s.pids_meaningful;
    let shown: Vec<&ProcRow> = s.rows.iter().filter(|r| r.state != 'Z').collect();
    let ordered = tree_order(&shown);
    // One launch is what the holder block already says is running. Several
    // need telling apart.
    let launches: std::collections::HashSet<_> = ordered
        .iter()
        .filter(|(_, depth)| *depth == 0)
        // Older replies carry only the label. A missing token alone
        // supplies no evidence of another launch.
        .filter_map(|(r, _)| r.cohort.map(Ok).or_else(|| r.launched.as_deref().map(Err)))
        .collect();
    let rows: Vec<_> = ordered
        .iter()
        .map(|&(r, depth)| {
            let launched = r
                .launched
                .as_deref()
                .filter(|_| depth == 0 && launches.len() > 1)
                .unwrap_or_default();
            let io = |n: Option<u64>| n.filter(|n| *n > 0).map(bytes).unwrap_or_default();
            vec![
                if pids {
                    r.pid.to_string()
                } else {
                    String::new()
                },
                r.cpu_milli.map_or_else(|| "n/a".into(), cores),
                observed_duration(r.cpu_ms),
                observed_rss(r.rss_kb),
                observed_duration(r.age_ms),
                io(r.read_bytes),
                io(r.write_bytes),
                if matches!(r.state, 'R' | 'S') {
                    String::new()
                } else {
                    r.state.to_string()
                },
                cut(launched, width.map(|_| MAX_LAUNCH_CHARS)),
                format!("{}{}", "  ".repeat(depth), short_program(&r.argv)),
            ]
        })
        .collect();
    let columns = [
        ("PID", Align::Right),
        ("CORES", Align::Right),
        ("CPU", Align::Right),
        ("RSS", Align::Right),
        ("UP", Align::Right),
        ("READ", Align::Right),
        ("WRITTEN", Align::Right),
        ("STATE", Align::Left),
        ("LAUNCHED", Align::Left),
        ("COMMAND", Align::Left),
    ];
    for line in table(&columns, &rows, width.map(|w| w.saturating_sub(2))) {
        out.push(format!("  {line}"));
    }
    let omitted = s
        .omitted
        .saturating_sub(zombies.saturating_sub(kept_zombies));
    if omitted > 0 {
        out.push(format!("  ... and {omitted} more not shown"));
    }
}

/// A command line with its program's directory left out. The row holds
/// rendered text (`history::diagnostic_argv`): a program with a space in its
/// path is quoted, a home directory reads `~`, and a long line is cut, maybe
/// inside the quotes.
fn short_program(argv: &str) -> std::borrow::Cow<'_, str> {
    let quoted = argv.strip_prefix('"');
    let text = quoted.unwrap_or(argv);
    let mut escaped = false;
    let end = text
        .find(|c: char| {
            if quoted.is_none() {
                return c == ' ';
            }
            let closes = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            closes
        })
        .unwrap_or(text.len());
    let (program, rest) = text.split_at(end);
    let Some((_, name)) = program
        .rsplit_once('/')
        .filter(|_| program.starts_with('/') || program.starts_with("~/"))
    else {
        return argv.into();
    };
    if quoted.is_none() {
        return argv[program.len() - name.len()..].into();
    }
    // The space can have been in the directory alone.
    if name.contains([' ', '\\', '\'']) {
        format!("\"{name}{rest}").into()
    } else {
        format!("{name}{}", rest.strip_prefix('"').unwrap_or(rest)).into()
    }
}

fn observed_rss(kb: Option<u64>) -> String {
    kb.map_or_else(|| "n/a".into(), |kb| bytes(kb.saturating_mul(1024)))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn sample_ext() -> Extension {
        Extension {
            activities: Some(vec![
                ActivityRow {
                    id: 1,
                    parent: None,
                    elapsed_ms: 60_000,
                    progress: None,
                    label: "verify merge".into(),
                    narration: None,
                },
                ActivityRow {
                    id: 2,
                    parent: Some(1),
                    elapsed_ms: 5_000,
                    progress: Some((3, 7)),
                    label: "osmium apply-changes".into(),
                    narration: Some("step\twith tab".into()),
                },
            ]),
            activities_omitted: 0,
            narration: Some(("plan".into(), 10)),
            marker: Some(("phase2".into(), 20)),
            sample: Some(SampleView {
                age_ms: 100,
                interval_ms: 250,
                pids_meaningful: true,
                inventory: Inventory::Observed,
                observed: 1,
                omitted: 0,
                unreadable: 2,
                cpu_milli_total: 980,
                rss_kb_total: 4096,
                rss_missing: 0,
                counts: Some(SampleCounts {
                    zombies: 0,
                    cpu_rated: 1,
                }),
                rows: vec![ProcRow {
                    pid: 42,
                    ppid: 41,
                    via: "TD".into(),
                    cpu_milli: Some(980),
                    cpu_ms: Some(12_000),
                    rss_kb: Some(4096),
                    age_ms: Some(5_000),
                    state: 'R',
                    read_bytes: Some(10),
                    write_bytes: None,
                    cohort: Some(1),
                    launched: Some("osmium [verify merge]".into()),
                    argv: "osmium apply-changes a b".into(),
                }],
                cgroup: Some(CgroupRow {
                    name: "brokkr-x".into(),
                    since_entry_ms: 9,
                    cpu_usec: Some(7),
                    cpu_milli: None,
                    memory_bytes: Some(1),
                    members: 3,
                    members_complete: None,
                }),
            }),
            collecting: true,
        }
    }

    #[test]
    fn extension_round_trips() {
        let ext = sample_ext();
        let encoded = ext.encode();
        let lines: Vec<&str> = encoded.lines().collect();
        let back = Extension::decode(lines.iter().copied()).unwrap();
        let mut want = ext;
        want.activities.as_mut().unwrap()[1].narration = Some("step with tab".into());
        assert_eq!(back, want);
    }

    #[test]
    fn unknowns_and_measured_zeroes_round_trip_with_legacy_numeric_columns() {
        let mut ext = sample_ext();
        let sample = ext.sample.as_mut().unwrap();
        sample.rows[0].cpu_milli = None;
        sample.rows[0].cpu_ms = None;
        sample.rows[0].age_ms = None;
        sample.cgroup.as_mut().unwrap().cpu_usec = None;
        sample.counts.as_mut().unwrap().cpu_rated = 0;
        sample.cpu_milli_total = 0;

        let encoded = ext.encode();
        let lines: Vec<_> = encoded.lines().collect();
        let decoded = Extension::decode(lines.iter().copied()).unwrap();
        let report = render(&decoded, true, None).join("\n");
        assert!(report.contains("CPU rate n/a"));
        assert!(report.contains("hold CPU n/a"));
        assert!(report.contains("42    n/a  n/a  4 MB  n/a"), "{report}");

        let legacy: Vec<_> = lines
            .into_iter()
            .filter(|line| !line.starts_with("x1.sample_facts="))
            .collect();
        let old = Extension::decode(legacy).unwrap().sample.unwrap();
        assert!(old.counts.is_none());
        assert_eq!(old.rows[0].cpu_ms, Some(0));
        assert_eq!(old.rows[0].age_ms, Some(0));
        assert_eq!(old.cgroup.unwrap().cpu_usec, Some(0));

        let sample = ext.sample.as_mut().unwrap();
        sample.rows[0].cpu_milli = Some(0);
        sample.rows[0].cpu_ms = Some(0);
        sample.rows[0].age_ms = Some(0);
        sample.cgroup.as_mut().unwrap().cpu_usec = Some(0);
        sample.counts.as_mut().unwrap().cpu_rated = 1;
        let encoded = ext.encode();
        let decoded = Extension::decode(encoded.lines()).unwrap();
        let report = render(&decoded, true, None).join("\n");
        assert!(!report.contains("n/a"));
        assert!(report.contains("hold CPU 0ms"));
        assert!(report.contains("42   0.00  0ms  4 MB  0ms"), "{report}");
    }

    #[test]
    fn local_and_socket_samples_keep_the_same_rows_and_count_all_zombies() {
        let mut ext = sample_ext();
        let mut activity = ext.activities.as_ref().unwrap()[0].clone();
        activity.label = "\u{1f600}".repeat(200);
        activity.narration = Some(activity.label.clone());
        ext.activities = Some(vec![activity; 64]);
        let sample = ext.sample.as_mut().unwrap();
        let mut row = sample.rows[0].clone();
        row.argv = "x".repeat(250);
        sample.rows = (100..300)
            .map(|pid| ProcRow { pid, ..row.clone() })
            .collect();
        sample.rows.extend((300..307).map(|pid| ProcRow {
            pid,
            state: 'Z',
            cpu_milli: None,
            ..row.clone()
        }));
        sample.observed = 207;
        sample.counts = Some(SampleCounts {
            zombies: 7,
            cpu_rated: 200,
        });
        sample.bound_rows();
        assert!(sample.rows.len() < 200);
        assert_eq!(sample.rows.len() + sample.omitted, sample.observed);

        let encoded = ext.encode();
        let decoded = Extension::decode(encoded.lines()).unwrap();
        assert!(decoded.activities_omitted > 0);
        assert_eq!(decoded.sample, ext.sample);
        let report = render(&decoded, true, None).join("\n");
        assert!(report.contains("7 exited awaiting reap"));
        assert!(report.contains("200/207 CPU rates available"));
        let sample = decoded.sample.unwrap();
        assert!(report.contains(&format!("{} more not shown", sample.omitted - 7)));
    }

    #[test]
    fn activities_hidden_by_depth_are_added_to_omissions() {
        let ext = Extension {
            activities: Some(
                (1..=15)
                    .map(|id| ActivityRow {
                        id,
                        parent: (id > 1).then_some(id - 1),
                        elapsed_ms: 0,
                        progress: None,
                        label: format!("step {id}"),
                        narration: None,
                    })
                    .collect(),
            ),
            activities_omitted: 3,
            ..Extension::default()
        };
        let report = render(&ext, true, None).join("\n");
        assert!(report.contains("step 13 ("));
        assert!(!report.contains("step 14 ("));
        assert!(report.contains("5 more activities not shown"));
    }

    #[test]
    fn rows_read_as_a_tree_parent_first() {
        let mut ext = sample_ext();
        let base = ext.sample.as_ref().unwrap().rows[0].clone();
        let row = |pid: u32, ppid: u32, argv: &str| ProcRow {
            pid,
            ppid,
            argv: argv.into(),
            ..base.clone()
        };
        // Busiest first, as the sender orders them: child, then parent, then
        // an unrelated root whose parent is not in the sample.
        ext.sample.as_mut().unwrap().rows = vec![
            row(30, 20, "child"),
            row(20, 10, "parent"),
            row(50, 1, "other"),
        ];
        let text = render(&ext, true, None).join("\n");
        let commands: Vec<_> = text
            .lines()
            .skip_while(|line| !line.contains("COMMAND"))
            .skip(1)
            .collect();
        assert_eq!(commands.len(), 3, "{text}");
        assert!(commands[0].ends_with("  parent"), "{text}");
        assert!(commands[1].ends_with("    child"), "{text}");
        assert!(commands[2].ends_with("  other"), "{text}");
    }

    #[test]
    fn no_version_line_means_no_extension() {
        assert!(Extension::decode(["x1.act=1\t\t0\t\t\tl\t"]).is_none());
        assert!(Extension::decode(["cpu_secs=3"]).is_none());
    }

    #[test]
    fn a_malformed_line_drops_the_whole_extension() {
        assert!(Extension::decode(["x1=1", "x1.act=nope"]).is_none());
    }

    #[test]
    fn the_extension_is_bounded() {
        let mut ext = sample_ext();
        let row = ext.sample.as_ref().unwrap().rows[0].clone();
        let mut big = row;
        big.argv = "x".repeat(250);
        ext.sample.as_mut().unwrap().rows = vec![big; 1000];
        let encoded = ext.encode();
        assert!(encoded.len() <= EXT_BUDGET, "{}", encoded.len());
        let back = Extension::decode(encoded.lines()).unwrap();
        let s = back.sample.unwrap();
        assert_eq!(s.rows.len() + s.omitted, 1000);
    }

    /// Wide activity labels and narrations (four-byte chars, at the clip
    /// length) cannot push the reply past the budget either; what is left out
    /// is counted.
    #[test]
    fn activities_are_bounded_too() {
        let mut ext = sample_ext();
        let wide = "\u{1F600}".repeat(200);
        let row = ActivityRow {
            id: 1,
            parent: None,
            elapsed_ms: 1,
            progress: None,
            label: wide.clone(),
            narration: Some(wide.clone()),
        };
        ext.activities = Some(vec![row; 64]);
        ext.narration = Some((wide.clone(), 1));
        ext.marker = Some((wide, 1));
        let encoded = ext.encode();
        assert!(encoded.len() <= EXT_BUDGET, "{}", encoded.len());
        let back = Extension::decode(encoded.lines()).unwrap();
        assert_eq!(back.activities.unwrap().len() + back.activities_omitted, 64);
    }

    #[test]
    fn render_nests_activities_and_names_the_measures() {
        let lines = render(&sample_ext(), true, None);
        let all = lines.join("\n");
        assert!(all.contains("doing: verify merge (1m"), "{all}");
        assert!(all.contains("  osmium apply-changes (5"), "{all}");
        assert!(all.contains("3/7"), "{all}");
        assert!(all.contains("osmium apply-changes a b"), "{all}");
        assert!(
            all.contains("processes: 0.98 cores, RSS 4 MB, hold CPU 0ms"),
            "{all}"
        );
        assert!(all.contains("last marker: phase2"), "{all}");
        assert!(all.contains("PID"), "{all}");
        assert!(!all.contains("LAUNCHED"), "{all}");
        let hidden = render(&sample_ext(), false, None).join("\n");
        assert!(!hidden.contains("PID"), "{hidden}");
    }

    #[test]
    fn the_brief_report_has_the_load_and_the_outermost_activity() {
        let mut ext = sample_ext();
        assert_eq!(brief_load(&ext), ["0.98 cores", "RSS 4 MB"]);
        assert_eq!(brief_activities(&ext), ["doing: verify merge (1m00s)"]);

        let sample = ext.sample.as_mut().unwrap();
        sample.age_ms = 5_000;
        assert_eq!(
            brief_load(&ext).last().map(String::as_str),
            Some("sampled 5.0s ago")
        );
        ext.sample.as_mut().unwrap().observed = 0;
        assert!(brief_load(&ext).is_empty());
        // The holder left the outer activity out of its reply.
        ext.activities.as_mut().unwrap().remove(0);
        assert_eq!(brief_activities(&ext).len(), 1);
    }

    #[test]
    fn launch_column_tracks_cohorts_across_the_socket() {
        let mut ext = sample_ext();
        let rows = &mut ext.sample.as_mut().unwrap().rows;
        let mut other = rows[0].clone();
        other.pid = 43;
        other.cohort = Some(2);
        rows.push(other);
        let encoded = ext.encode();
        let decoded = Extension::decode(encoded.lines()).unwrap();
        assert!(render(&decoded, true, None).join("\n").contains("LAUNCHED"));

        let rows = &mut ext.sample.as_mut().unwrap().rows;
        rows[1].cohort = Some(1);
        rows[1].launched = Some("from osmium under verify".into());
        assert!(!render(&ext, true, None).join("\n").contains("LAUNCHED"));

        for row in &mut ext.sample.as_mut().unwrap().rows {
            row.cohort = None;
        }
        assert!(render(&ext, true, None).join("\n").contains("LAUNCHED"));
    }

    #[test]
    fn a_program_loses_its_directory_whatever_its_quoting() {
        for (argv, short) in [
            ("/usr/bin/tool -d /srv", "tool -d /srv"),
            ("~/target/debug/tool x", "tool x"),
            ("./tool a/b", "./tool a/b"),
            ("[kworker/0:1]", "[kworker/0:1]"),
            (
                r#""/target dir/bin/my tool" --skip a/b"#,
                r#""my tool" --skip a/b"#,
            ),
            (r#""/target dir/bin/tool" --skip"#, "tool --skip"),
            (r#""/a \"b\" c/my \"x\" tool" y"#, r#""my \"x\" tool" y"#),
            (r#""/target dir/bin/my to"#, r#""my to"#),
            (r#""my tool" /srv"#, r#""my tool" /srv"#),
        ] {
            assert_eq!(short_program(argv), short, "{argv}");
        }
    }

    #[test]
    fn several_launches_are_told_apart_and_programs_lose_their_directory() {
        let mut ext = sample_ext();
        let sample = ext.sample.as_mut().unwrap();
        let mut other = sample.rows[0].clone();
        other.pid = 43;
        other.argv = "/usr/lib/openssh/sftp-server -d /srv".into();
        other.cohort = Some(2);
        other.launched = Some("under serve".into());
        sample.rows.push(other);
        let all = render(&ext, true, None).join("\n");
        assert!(all.contains("LAUNCHED"), "{all}");
        assert!(all.contains("under serve"), "{all}");
        assert!(all.contains("  sftp-server -d /srv"), "{all}");
    }
}
