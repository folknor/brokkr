//! Completed intervals on one monotonic clock. Only fixed categories,
//! declared names, counts and opaque identities belong in event details.

mod show;
mod store;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) use show::{check, show};

pub(crate) const VERSION: u32 = 2;
const LIMIT: usize = 8 * 1024 * 1024;
static ACTIVE: OnceLock<Recording> = OnceLock::new();

struct Recording {
    root: PathBuf,
    id: String,
    command: &'static str,
    origin: Instant,
    events: Mutex<Vec<u8>>,
    full: AtomicBool,
    lost: AtomicU64,
}

pub(crate) fn id() -> Option<String> {
    Some(ACTIVE.get()?.id.clone())
}

pub(crate) fn begin(start: Instant, command: &'static str, root: &Path) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let _ignored = ACTIVE.set(Recording {
        root: root.into(),
        command,
        id: format!("{epoch:020x}{:08x}", std::process::id()),
        origin: start,
        full: AtomicBool::new(false),
        lost: AtomicU64::new(0),
        events: Mutex::default(),
    });
}

pub(crate) fn finish(code: i32) {
    let Some(r) = ACTIVE.get() else { return };
    // No more children. Keep these dispositions through process exit,
    // including on any threads still alive at shutdown.
    for signal in [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGXFSZ,
        libc::SIGXCPU,
    ] {
        // SAFETY: SIG_IGN installs no Rust callback.
        if unsafe { libc::signal(signal, libc::SIG_IGN) } == libc::SIG_ERR {
            return;
        }
    }
    let Ok(mut events) = r.events.lock().map(|mut e| std::mem::take(&mut *e)) else {
        return;
    };
    let footer = json!({"version":VERSION,"id":r.id,"command":r.command,
        "elapsed_us":micros(r.origin.elapsed()),"exit":code,"lost":r.lost.load(Ordering::Relaxed)});
    if serde_json::to_writer(&mut events, &footer).is_ok() {
        let _ignored = store::save(&r.root, &r.id, &events);
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Config permits free-form display text. Keep identifiers readable and
/// give other labels a stable key across the lane and inventory events.
pub(crate) fn label(name: &str) -> String {
    if name.len() <= 80
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        name.to_owned()
    } else {
        format!("@{}", identity(name))
    }
}

pub(crate) fn identity(value: &str) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(value.as_bytes()))
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Interval {
    pub(crate) kind: String,
    pub(crate) start_us: u64,
    pub(crate) end_us: u64,
    pub(crate) detail: Value,
}

// Once a row doesn't fit, count omissions without constructing their details.
fn active() -> Option<&'static Recording> {
    let r = ACTIVE.get()?;
    if !r.full.load(Ordering::Relaxed) {
        return Some(r);
    }
    r.lost.fetch_add(1, Ordering::Relaxed);
    None
}

pub(crate) struct Span(&'static str, Option<(Instant, Value)>);

pub(crate) fn span(kind: &'static str) -> Span {
    detail(kind, || Value::Null)
}

pub(crate) fn detail(kind: &'static str, fields: impl FnOnce() -> Value) -> Span {
    Span(kind, active().map(|_| (Instant::now(), fields())))
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((start, value)) = self.1.take() {
            interval(self.0, start, start.elapsed(), || value);
        }
    }
}

pub(crate) fn fact(kind: &'static str, fields: impl FnOnce() -> Value) {
    interval(kind, Instant::now(), Duration::ZERO, fields);
}

pub(crate) fn interval(
    kind: &'static str,
    start: Instant,
    elapsed: Duration,
    fields: impl FnOnce() -> Value,
) {
    let Some(r) = active() else { return };
    let row = serde_json::to_vec(&Interval {
        kind: kind.into(),
        start_us: micros(start.duration_since(r.origin)),
        end_us: micros((start + elapsed).duration_since(r.origin)),
        detail: fields(),
    });
    if let Ok(mut bytes) = r.events.lock() {
        if let Ok(row) = row
            && !r.full.load(Ordering::Relaxed)
            && bytes.len() + row.len() < LIMIT
        {
            bytes.extend(row);
            bytes.push(b'\n');
            if bytes.len() < LIMIT {
                return;
            }
        } else {
            r.lost.fetch_add(1, Ordering::Relaxed);
        }
        r.full.store(true, Ordering::Relaxed);
    }
}
