//! Completed intervals on one monotonic clock. Only fixed categories,
//! declared names, counts and opaque identities belong in event details.

mod show;
mod store;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use brokkr_build_plan::timing::now;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) use show::show;
pub(crate) use store::{PRUNE, prune};

pub(crate) const VERSION: u32 = 2;
const LIMIT: usize = 8 * 1024 * 1024;
static ACTIVE: OnceLock<Recording> = OnceLock::new();

struct Recording {
    root: PathBuf,
    id: String,
    command: &'static str,
    origin: u64,
    events: Mutex<Events>,
}

#[derive(Default)]
struct Events {
    bytes: Vec<u8>,
    lost: u64,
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
        origin: now().saturating_sub(micros(start.elapsed())),
        events: Mutex::default(),
    });
}

pub(crate) fn finish(console: &crate::output::ConsoleSession, code: i32) {
    let Some(r) = ACTIVE.get() else { return };
    let Ok(mut events) = r.events.lock().map(|mut e| std::mem::take(&mut *e)) else {
        return;
    };
    let footer = json!({"version":VERSION,"id":r.id,"command":r.command,
        "elapsed_us":now().saturating_sub(r.origin),"exit":code,"lost":events.lost});
    if serde_json::to_writer(&mut events.bytes, &footer).is_ok() {
        let _ignored = store::save(console, &r.root, &r.id, &events.bytes);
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
struct Interval {
    kind: String,
    start_us: u64,
    end_us: u64,
    detail: Value,
}

fn event(kind: &str, start: u64, end: u64, detail: Value) {
    let Some(r) = ACTIVE.get() else { return };
    let row = serde_json::to_vec(&Interval {
        kind: kind.into(),
        start_us: start.saturating_sub(r.origin),
        end_us: end.saturating_sub(r.origin),
        detail,
    });
    if let Ok(mut e) = r.events.lock() {
        if let Ok(bytes) = row
            && e.bytes.len() + bytes.len() < LIMIT
        {
            e.bytes.extend(bytes);
            e.bytes.push(b'\n');
        } else {
            e.lost += 1;
        }
    }
}

pub(crate) struct Span(&'static str, u64, Value);

pub(crate) fn span(kind: &'static str) -> Span {
    detail(kind, || Value::Null)
}

pub(crate) fn detail(kind: &'static str, fields: impl FnOnce() -> Value) -> Span {
    if ACTIVE.get().is_some() {
        Span(kind, now(), fields())
    } else {
        Span(kind, 0, Value::Null)
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if self.1 != 0 {
            event(self.0, self.1, now(), self.2.take());
        }
    }
}

pub(crate) fn fact(kind: &'static str, fields: impl FnOnce() -> Value) {
    if ACTIVE.get().is_some() {
        let at = now();
        event(kind, at, at, fields());
    }
}

pub(crate) fn interval(
    kind: &'static str,
    start: Instant,
    elapsed: Duration,
    fields: impl FnOnce() -> Value,
) {
    if ACTIVE.get().is_some() {
        let begin = now().saturating_sub(micros(start.elapsed()));
        event(kind, begin, begin.saturating_add(micros(elapsed)), fields());
    }
}

/// Number attempts within this recording, including concurrent ones.
pub(crate) fn cargo() -> (Span, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    (detail("cargo", || json!({"attempt":id})), id)
}

pub(crate) fn collect(attempt: usize, built: Option<&brokkr_build_store::Built>) {
    let Some(r) = ACTIVE.get() else { return };
    let Some(times) = built.and_then(|b| b.outcome.as_ref()?.timings.as_ref()) else {
        if let Ok(mut e) = r.events.lock() {
            e.lost += 1;
        }
        return;
    };
    event(
        "planning",
        times.planning.0,
        times.planning.1,
        json!({"attempt":attempt}),
    );
    for call in &times.compilers {
        let target = call.unit.and_then(|i| {
            let units = &built?.plan.as_ref()?.units;
            units.get(units.binary_search_by_key(&i, |u| u.index).ok()?)
        });
        event(
            "compiler",
            call.start,
            call.end,
            json!({"attempt":attempt,"unit":call.unit,
            "success":call.success,"package":target.map(|u|&u.package),"target":target.map(|u|&u.target),
            "mode":target.map(|u|&u.mode),"hash":target.map(|u|&u.hash)}),
        );
    }
}
