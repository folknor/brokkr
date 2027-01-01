//! The shared line-oriented identity schema for holder, queue, status and
//! serve records. The standalone guard reads only the `auth` line on the
//! lock inode, whose writer and bounded reader are `brokkr_lock::auth`.

use brokkr_lock::{AcqId, AuthHash};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::process::{BootId, HostScope, NsInode, Pid, ProcIdentity, ProcNamespaces, StartTicks};

/// The capability hash, also written on the permanent lock inode for the guard.
pub const AUTH: &str = brokkr_lock::protocol::AUTH_KEY;

/// Split a record into `key -> raw value`, first occurrence winning: a value
/// is exactly what follows the first `=`, untrimmed. Every value a writer
/// emits is unpadded, and a project key or a root may itself begin or end with
/// whitespace, which `brokkr kill`'s scope compares as written. `None` when
/// the bytes are not UTF-8.
pub fn fields(bytes: &[u8]) -> Option<HashMap<&str, &str>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            out.entry(key).or_insert(value);
        }
    }
    Some(out)
}

pub(crate) const RECORD_VERSION: &str = "1";
const VERSION: &str = "schema";
const PID: &str = "pid";
const STARTTIME: &str = "starttime";
const BOOT_ID: &str = "boot_id";
const ACQ: &str = "acq";
const ACQUIRED_MS: &str = "acquired_ms";
const PID_NS: &str = "pid_ns";
const TIME_NS: &str = "time_ns";
const CODEX_THREAD: &str = "codex_thread";
const CODEX_SESSION: &str = "codex_session";
const DRAINING: &str = "draining";
const CHILD_PID: &str = "child_pid";
const CHILD_STARTTIME: &str = "child_starttime";
const CHILD_PIDS: &str = "child_pids";
const MOCK_PIDS: &str = "mock_pids";
const PROGRESS: &str = "progress";
const CONFIGURED: &str = "configured";
const PROJECT: &str = "project";
const COMMAND: &str = "command";
const ROOT: &str = "root";
const ARGS: &str = "args";

/// The project key when configured and the native state root in either case.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredScope", into = "StoredScope")]
pub struct Scope {
    pub project: Option<String>,
    pub root: PathBuf,
}

impl Scope {
    pub(crate) fn new(project: Option<&str>, root: &Path) -> Self {
        Self {
            project: project.map(str::to_owned),
            root: root.to_owned(),
        }
    }

    pub(crate) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "{CONFIGURED}={}", u8::from(self.project.is_some()))?;
        text(out, PROJECT, self.project.as_deref().unwrap_or_default())?;
        write_path(out, ROOT, &self.root)
    }

    pub(crate) fn read(fields: &Fields<'_>) -> Option<Self> {
        let configured = match fields.raw(CONFIGURED) {
            Some("1") => true,
            Some("0") => false,
            None if fields.legacy => true,
            _ => return None,
        };
        let project = fields.text(PROJECT)?;
        let root = fields.path(ROOT).or_else(|| {
            (fields.legacy && fields.raw(ROOT).is_none() && fields.raw("root_bytes").is_none())
                .then(PathBuf::new)
        })?;
        Some(Self {
            project: configured.then_some(project),
            root,
        })
    }
}

// The durable serve intent stores the same scope in its JSON envelope.
#[derive(Deserialize, Serialize)]
struct StoredScope {
    configured: bool,
    project: String,
    root: OsString,
}

impl From<StoredScope> for Scope {
    fn from(scope: StoredScope) -> Self {
        Self {
            project: scope.configured.then_some(scope.project),
            root: scope.root.into(),
        }
    }
}

impl From<Scope> for StoredScope {
    fn from(scope: Scope) -> Self {
        Self {
            configured: scope.project.is_some(),
            project: scope.project.unwrap_or_else(|| "brokkr".into()),
            root: scope.root.into_os_string(),
        }
    }
}

/// Process namespace facts remain independently optional when procfs is
/// restricted. Signalling callers still need a positively verified identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "StoredProcessScope", into = "StoredProcessScope")]
pub struct ProcessScope {
    pub boot: Option<BootId>,
    pub pid: Option<NsInode>,
    pub time: Option<NsInode>,
}

impl ProcessScope {
    pub(crate) fn current() -> Self {
        let namespaces = ProcNamespaces::current();
        Self {
            boot: crate::process::local_boot_id(),
            pid: namespaces.pid,
            time: namespaces.time,
        }
    }

    pub(crate) fn complete(&self) -> Option<HostScope> {
        Some(HostScope::new(self.boot.clone()?, self.pid?, self.time?))
    }

    pub(crate) fn shares_namespace(&self) -> bool {
        crate::process::shares_namespaces(self.pid, self.time)
    }

    pub(crate) fn foreign_pid_namespace(&self) -> Option<NsInode> {
        self.pid.filter(|&holder| {
            crate::process::namespace_inode("/proc/self/ns/pid").is_some_and(|own| own != holder)
        })
    }

    pub(crate) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        text(out, BOOT_ID, self.boot.as_ref().map_or("", BootId::as_str))?;
        number(out, PID_NS, self.pid.map(NsInode::get))?;
        number(out, TIME_NS, self.time.map(NsInode::get))
    }

    pub(crate) fn read(fields: &Fields<'_>) -> Option<Self> {
        Some(Self {
            boot: BootId::new(&fields.required_text(BOOT_ID)?),
            pid: optional(&fields.required_text(PID_NS)?, NsInode::parse)?,
            time: optional(&fields.required_text(TIME_NS)?, NsInode::parse)?,
        })
    }
}

#[derive(Deserialize, Serialize)]
struct StoredProcessScope {
    boot_id: String,
    pid_ns: String,
    time_ns: String,
}

impl TryFrom<StoredProcessScope> for ProcessScope {
    type Error = &'static str;

    fn try_from(scope: StoredProcessScope) -> Result<Self, Self::Error> {
        Ok(Self {
            boot: BootId::new(&scope.boot_id),
            pid: optional(&scope.pid_ns, NsInode::parse).ok_or("invalid PID namespace")?,
            time: optional(&scope.time_ns, NsInode::parse).ok_or("invalid time namespace")?,
        })
    }
}

impl From<ProcessScope> for StoredProcessScope {
    fn from(scope: ProcessScope) -> Self {
        let namespace = |value: Option<NsInode>| {
            value
                .map(|inode| inode.get().to_string())
                .unwrap_or_default()
        };
        Self {
            boot_id: scope
                .boot
                .map(|boot| boot.as_str().to_owned())
                .unwrap_or_default(),
            pid_ns: namespace(scope.pid),
            time_ns: namespace(scope.time),
        }
    }
}

impl From<HostScope> for ProcessScope {
    fn from(scope: HostScope) -> Self {
        Self {
            boot: Some(scope.boot().clone()),
            pid: Some(scope.pid_ns()),
            time: Some(scope.time_ns()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordedProcess {
    pub(crate) pid: Pid,
    pub(crate) start: Option<StartTicks>,
}

impl RecordedProcess {
    pub(crate) fn identity(self) -> Option<ProcIdentity> {
        Some(ProcIdentity::new(self.pid, self.start?))
    }

    fn parse(pid: &str, start: &str) -> Option<Self> {
        Some(Self {
            pid: Pid::new(pid.parse().ok()?)?,
            start: optional(start, StartTicks::parse)?,
        })
    }
}

/// The common invocation identity. Queue and status can represent incomplete
/// observations, but any PID used for signalling must have start ticks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub scope: Scope,
    pub command: String,
    pub args: String,
    pub codex_thread: String,
    pub host: ProcessScope,
    pub(crate) process: Option<RecordedProcess>,
}

impl Identity {
    pub(crate) fn capture(scope: Scope, command: String, args: String) -> Self {
        Self {
            scope,
            command,
            args,
            codex_thread: crate::startup::var("CODEX_THREAD_ID").unwrap_or_default(),
            host: ProcessScope::current(),
            process: Pid::new(std::process::id()).map(|pid| RecordedProcess {
                pid,
                start: crate::process::ProcStat::read_self()
                    .ok()
                    .map(|stat| stat.start()),
            }),
        }
    }

    // This block precedes the authorization key and contains only bounded
    // process tokens. Invocation strings can exceed the guard's prefix cap.
    pub(crate) fn write_process(&self, out: &mut impl Write) -> io::Result<()> {
        number(
            out,
            PID,
            self.process.map(|record| u64::from(record.pid.get())),
        )?;
        number(
            out,
            STARTTIME,
            self.process
                .and_then(|record| record.start)
                .map(StartTicks::get),
        )?;
        self.host.write(out)
    }

    pub(crate) fn write_invocation(&self, out: &mut impl Write) -> io::Result<()> {
        self.scope.write(out)?;
        text(out, COMMAND, &self.command)?;
        text(out, CODEX_THREAD, &self.codex_thread)?;
        // Required by the external status decoder.
        text(out, CODEX_SESSION, "")?;
        text(out, ARGS, &self.args)
    }

    pub(crate) fn read(fields: &Fields<'_>) -> Option<Self> {
        let pid = fields.required_text(PID)?;
        let start = fields.required_text(STARTTIME)?;
        Some(Self {
            scope: Scope::read(fields)?,
            command: fields.required_text(COMMAND)?,
            args: fields.required_text(ARGS)?,
            codex_thread: fields.required_text(CODEX_THREAD)?,
            host: ProcessScope::read(fields)?,
            process: if pid.is_empty() && start.is_empty() && fields.legacy {
                None
            } else {
                Some(RecordedProcess::parse(&pid, &start)?)
            },
        })
    }
}

/// A versioned field view. The legacy format predates the schema field.
/// Duplicate keys keep first-occurrence semantics for the in-place record.
pub(crate) struct Fields<'a> {
    raw: std::collections::HashMap<&'a str, &'a str>,
    legacy: bool,
}

impl<'a> Fields<'a> {
    pub(crate) fn new(text: &'a str) -> Option<Self> {
        let raw = fields(text.as_bytes())?;
        let legacy = match raw.get(VERSION).copied() {
            None => true,
            Some(RECORD_VERSION) => false,
            _ => return None,
        };
        Some(Self { raw, legacy })
    }

    pub(crate) fn raw(&self, key: &str) -> Option<&'a str> {
        self.raw.get(key).copied()
    }

    pub(crate) fn text(&self, key: &str) -> Option<String> {
        self.raw(key).map(unescape_value)
    }

    fn required_text(&self, key: &str) -> Option<String> {
        self.text(key).or_else(|| self.legacy.then(String::new))
    }

    pub(crate) fn path(&self, key: &str) -> Option<PathBuf> {
        if let Some(bytes) = self.raw(&format!("{key}_bytes"))
            && !bytes.is_empty()
        {
            return decode_path(bytes);
        }
        self.text(key)
            .filter(|value| !value.contains('\0'))
            .map(PathBuf::from)
    }

    pub(crate) fn acquisition(&self) -> Option<Option<AcqId>> {
        optional(&self.required_text(ACQ)?, AcqId::parse)
    }

    pub(crate) fn progress(&self) -> Option<Option<(u32, u32)>> {
        let value = self.raw(PROGRESS).or_else(|| self.legacy.then_some(""))?;
        optional(value, |value| {
            let (run, total) = value.split_once('/')?;
            Some((run.parse().ok()?, total.parse().ok()?))
        })
    }
}

pub(crate) fn write_version(out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "{VERSION}={RECORD_VERSION}")
}

pub(crate) fn write_progress(out: &mut impl Write, progress: Option<(u32, u32)>) -> io::Result<()> {
    match progress {
        Some((run, total)) => writeln!(out, "{PROGRESS}={run}/{total}"),
        None => writeln!(out, "{PROGRESS}="),
    }
}

pub(crate) fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

pub(crate) fn optional<T>(value: &str, parse: impl FnOnce(&str) -> Option<T>) -> Option<Option<T>> {
    if value.is_empty() {
        Some(None)
    } else {
        parse(value).map(Some)
    }
}

fn number(out: &mut impl Write, key: &str, value: Option<u64>) -> io::Result<()> {
    match value {
        Some(value) => writeln!(out, "{key}={value}"),
        None => writeln!(out, "{key}="),
    }
}

fn text(out: &mut impl Write, key: &str, value: &str) -> io::Result<()> {
    write!(out, "{key}=")?;
    // Stream even large keys and argv through a bounded status writer.
    let mut start = 0;
    for (end, _) in value.char_indices().step_by(1024).skip(1) {
        out.write_all(escape_value(&value[start..end]).as_bytes())?;
        start = end;
    }
    out.write_all(escape_value(&value[start..]).as_bytes())?;
    out.write_all(b"\n")
}

pub(crate) fn write_acq(out: &mut impl Write, id: Option<&AcqId>) -> io::Result<()> {
    text(out, ACQ, id.map_or("", AcqId::as_str))
}

pub(crate) fn write_path(out: &mut impl Write, key: &str, path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    if let Some(text_path) = path.to_str() {
        text(out, key, text_path)?;
        return writeln!(out, "{key}_bytes=");
    }
    // Preserve the two-key encoding for every path, including native bytes.
    writeln!(out, "{key}=")?;
    write!(out, "{key}_bytes=")?;
    for byte in path.as_os_str().as_bytes() {
        write!(out, "{byte:02x}")?;
    }
    writeln!(out)
}

pub(crate) fn decode_path(hex: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    if hex.is_empty() || !hex.len().is_multiple_of(2) {
        return None;
    }
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    let bytes = pairs
        .iter()
        .map(|pair| {
            let byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            (byte != 0 && pair.iter().all(u8::is_ascii_hexdigit)).then_some(byte)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(std::ffi::OsString::from_vec(bytes).into())
}

#[derive(Default)]
pub struct Record {
    pub identity: Identity,
    pub acq_id: Option<AcqId>,
    /// When the flock was won, in Unix milliseconds.
    pub acquired_ms: Option<i64>,
    pub auth: Option<AuthHash>,
    pub draining: bool,
    pub(crate) children: Vec<RecordedProcess>,
    pub(crate) mocks: Vec<RecordedProcess>,
    pub progress: Option<(u32, u32)>,
}

impl Record {
    pub(super) fn write(&self, out: &mut impl Write) -> io::Result<()> {
        write_version(out)?;
        self.identity.write_process(out)?;
        write_acq(out, self.acq_id.as_ref())?;
        if let Some(at) = self.acquired_ms {
            writeln!(out, "{ACQUIRED_MS}={at}")?;
        }
        text(out, AUTH, self.auth.as_ref().map_or("", AuthHash::as_str))?;
        writeln!(out, "{DRAINING}={}", u8::from(self.draining))?;
        number(
            out,
            CHILD_PID,
            self.children
                .first()
                .map(|child| u64::from(child.pid.get())),
        )?;
        number(
            out,
            CHILD_STARTTIME,
            self.children
                .first()
                .and_then(|child| child.start)
                .map(StartTicks::get),
        )?;
        write_processes(out, CHILD_PIDS, &self.children)?;
        write_processes(out, MOCK_PIDS, &self.mocks)?;
        write_progress(out, self.progress)?;
        self.identity.write_invocation(out)
    }

    pub(super) fn decode(text: &str) -> Option<Self> {
        let fields = Fields::new(text)?;
        let identity = Identity::read(&fields)?;
        identity.process?;
        let mut children = read_processes(&fields.required_text(CHILD_PIDS)?)?;
        let child_pid = fields.required_text(CHILD_PID)?;
        let child_start = fields.required_text(CHILD_STARTTIME)?;
        if !child_pid.is_empty() || !child_start.is_empty() {
            let child = RecordedProcess::parse(&child_pid, &child_start)?;
            if children.is_empty() && fields.legacy {
                children.push(child);
            } else if children.first() != Some(&child) {
                return None;
            }
        }
        Some(Self {
            identity,
            acq_id: fields.acquisition()?,
            acquired_ms: optional(fields.raw(ACQUIRED_MS).unwrap_or_default(), |at| {
                at.parse().ok()
            })?,
            auth: optional(&fields.required_text(AUTH)?, AuthHash::parse)?,
            draining: parse_bool(
                fields
                    .raw(DRAINING)
                    .or_else(|| fields.legacy.then_some("0"))?,
            )?,
            children,
            mocks: read_processes(&fields.required_text(MOCK_PIDS)?)?,
            progress: fields.progress()?,
        })
    }

    pub fn process_identity(&self) -> Option<ProcIdentity> {
        self.identity.process?.identity()
    }

    pub fn pid(&self) -> u32 {
        self.identity.process.map_or(0, |process| process.pid.get())
    }

    pub fn acq(&self) -> &str {
        self.acq_id.as_ref().map_or("", AcqId::as_str)
    }
}

fn write_processes(out: &mut impl Write, key: &str, entries: &[RecordedProcess]) -> io::Result<()> {
    write!(out, "{key}=")?;
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            write!(out, ",")?;
        }
        write!(out, "{}:", entry.pid.get())?;
        if let Some(start) = entry.start {
            write!(out, "{}", start.get())?;
        }
    }
    writeln!(out)
}

fn read_processes(value: &str) -> Option<Vec<RecordedProcess>> {
    if value.is_empty() {
        return Some(Vec::new());
    }
    value
        .split(',')
        .map(|entry| {
            let (pid, start) = entry.split_once(':')?;
            RecordedProcess::parse(pid, start)
        })
        .collect()
}

pub fn escape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\n' => out.push_str("%0A"),
            '\r' => out.push_str("%0D"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn unescape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            match value.get(index + 1..index + 3) {
                Some("25") => {
                    out.push('%');
                    index += 3;
                    continue;
                }
                Some("0A") => {
                    out.push('\n');
                    index += 3;
                    continue;
                }
                Some("0D") => {
                    out.push('\r');
                    index += 3;
                    continue;
                }
                _ => {}
            }
        }
        let len = value[index..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&value[index..index + len]);
        index += len;
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::os::unix::ffi::OsStrExt as _;

    #[test]
    fn round_trip_keeps_acquisition_and_native_scope_with_partial_namespace() {
        let scope = Scope::new(
            Some(" %0A \n"),
            Path::new(std::ffi::OsStr::from_bytes(b"/root/\xff%\n")),
        );
        let id = brokkr_lock::AcqId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let record = Record {
            identity: Identity {
                scope,
                host: ProcessScope {
                    pid: Some(NsInode::new(9)),
                    ..ProcessScope::default()
                },
                process: RecordedProcess::parse("1", "42"),
                ..Identity::default()
            },
            acq_id: Some(id),
            acquired_ms: Some(-7),
            children: vec![RecordedProcess::parse("2", "").unwrap()],
            progress: Some((1, 2)),
            ..Record::default()
        };
        let mut bytes = Vec::new();
        record.write(&mut bytes).unwrap();
        let decoded = Record::decode(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_eq!(decoded.identity, record.identity);
        assert_eq!(decoded.acq_id, record.acq_id);
        assert_eq!(decoded.acquired_ms, record.acquired_ms);
        assert_eq!(decoded.children, record.children);
        assert_eq!(decoded.progress, record.progress);
    }

    #[test]
    fn missing_namespaces_never_authorize_local_pids() {
        let record = Record {
            identity: Identity {
                host: ProcessScope {
                    boot: BootId::new("known-boot"),
                    ..ProcessScope::default()
                },
                process: RecordedProcess::parse("1", "42"),
                ..Identity::default()
            },
            ..Record::default()
        };
        let mut bytes = Vec::new();
        record.write(&mut bytes).unwrap();
        let decoded = Record::decode(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert_eq!(decoded.identity, record.identity);
        assert!(!decoded.identity.host.shares_namespace());
    }

    #[test]
    fn malformed_scope_progress_and_child_lists_fail_closed() {
        for bad in [
            "configured=maybe\n",
            "progress=1/bad\n",
            "child_pids=2:8,bad\n",
            "child_pid=3\nchild_starttime=4\nchild_pids=2:8\n",
            "mock_pids=3:x\n",
            "root_bytes=f\n",
            "schema=2\n",
        ] {
            let text = format!("pid=1\nproject=p\nroot=/r\n{bad}");
            assert!(Record::decode(&text).is_none(), "{bad}");
        }
    }
}
