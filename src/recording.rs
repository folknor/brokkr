//! One command's monotonic timeline. Only fixed categories, declared names,
//! counts and opaque identities cross this boundary. Never pass a command,
//! environment, path, diagnostic or child output to a span.

mod show;
mod store;

use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use brokkr_build_plan::timing::{self, Timing, Work, now};
use serde_json::{Value, json};

pub(crate) use show::show;

pub(crate) const VERSION: u32 = 1;
static ACTIVE: OnceLock<Mutex<Writer>> = OnceLock::new();

struct Writer {
    dir: PathBuf,
    id: String,
    file: File,
    origin: u64,
    bytes: u64,
    lost: u64,
}

impl Writer {
    fn append(&mut self, mut event: Value) {
        event["at_us"] = Value::from(now().saturating_sub(self.origin));
        if let Ok(mut row) = serde_json::to_vec(&event) {
            row.push(b'\n');
            let len = row.len() as u64;
            if self.bytes + len <= store::MAX_RUN || event.get("exit").is_some() {
                self.bytes += len;
                if self.file.write_all(&row).is_ok() {
                    return;
                }
            }
        }
        self.lost += 1;
    }
}

pub(crate) fn id() -> Option<String> {
    Some(ACTIVE.get()?.lock().ok()?.id.clone())
}

fn enabled() -> bool {
    ACTIVE.get().is_some()
}

fn write(f: impl FnOnce(&mut Writer)) {
    if let Some(active) = ACTIVE.get()
        && let Ok(mut writer) = active.lock()
    {
        f(&mut writer);
    }
}

pub(crate) fn begin(start: Instant, command: &'static str, root: &Path) {
    let Ok((file, id, dir)) = store::create(root) else {
        return;
    };
    let mut writer = Writer {
        dir,
        id: id.clone(),
        file,
        origin: now().saturating_sub(micros(start.elapsed())),
        bytes: 0,
        lost: 0,
    };
    writer.append(json!({"version":VERSION,"id":id,"command":command}));
    let _ignored = ACTIVE.set(Mutex::new(writer));
}

pub(crate) fn finish(code: i32) {
    write(|w| {
        w.append(json!({"exit":code,"lost":w.lost}));
        let _ignored = store::prune(&w.dir, std::time::SystemTime::now());
        let _ignored = w.file.unlock();
    });
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

pub(crate) fn identity(value: &str) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(value.as_bytes()))
}

pub(crate) struct Span(u64);

/// A start survives even if the process never gets to drop the guard.
pub(crate) fn span(kind: &'static str) -> Span {
    detail(kind, || Value::Null)
}

pub(crate) fn detail(kind: &'static str, fields: impl FnOnce() -> Value) -> Span {
    let mut id = 0;
    write(|w| {
        id = w.bytes + 1;
        w.append(json!({"span":id,"kind":kind,"detail":fields()}));
    });
    Span(id)
}

impl Drop for Span {
    fn drop(&mut self) {
        if self.0 != 0 {
            write(|w| w.append(json!({"end":self.0})));
        }
    }
}

pub(crate) fn fact(kind: &'static str, fields: impl FnOnce() -> Value) {
    write(|w| {
        let at = now().saturating_sub(w.origin);
        w.append(json!({"kind":kind,"start_us":at,"end_us":at,"detail":fields()}));
    });
}

/// For operations where the existing observer already owns both clocks.
pub(crate) fn interval(
    kind: &'static str,
    start: Instant,
    elapsed: Duration,
    fields: impl FnOnce() -> Value,
) {
    write(|w| {
        let begin = now()
            .saturating_sub(micros(start.elapsed()))
            .saturating_sub(w.origin);
        w.append(json!({"kind":kind,"start_us":begin,"end_us":begin.saturating_add(micros(elapsed)),"detail":fields()}));
    });
}

pub(crate) struct Front {
    file: Option<File>,
    attempt: Span,
}

impl Front {
    pub(crate) fn start(request: &Path) -> Self {
        let attempt = span("cargo");
        let file = enabled()
            .then(|| {
                File::options()
                    .create_new(true)
                    .write(true)
                    .read(true)
                    .mode(0o600)
                    .open(request.with_file_name(timing::FILE))
                    .ok()
            })
            .flatten();
        Self { file, attempt }
    }

    pub(crate) fn stop(self) -> impl FnOnce(Option<&brokkr_build_plan::Plan>) {
        let attempt = self.attempt.0;
        drop(self.attempt);
        move |plan| collect(self.file, attempt, plan)
    }
}

fn collect(file: Option<File>, attempt: u64, plan: Option<&brokkr_build_plan::Plan>) {
    let Some(file) = file else {
        write(|w| w.lost += 1);
        return;
    };
    let mut planned = false;
    let units = std::cell::OnceCell::new();
    for line in BufReader::new(file.take(store::MAX_RUN))
        .lines()
        .map_while(Result::ok)
    {
        let Ok(t) = serde_json::from_str::<Timing>(&line) else {
            write(|w| w.lost += 1);
            continue;
        };
        let (kind, fields) = match t.work {
            Work::Plan => {
                planned = true;
                ("planning", Value::Null)
            }
            Work::Compile { unit, success } => {
                let target = unit.and_then(|i| {
                    let plan = plan?;
                    units
                        .get_or_init(|| {
                            plan.units
                                .iter()
                                .map(|u| (u.index, u))
                                .collect::<std::collections::HashMap<_, _>>()
                        })
                        .get(&i)
                });
                (
                    "compiler",
                    json!({"unit":unit,"success":success,
                        "package":target.map(|u| &u.package),"target":target.map(|u| &u.target),
                        "mode":target.map(|u| &u.mode),"hash":target.map(|u| &u.hash)}),
                )
            }
        };
        write(|w| {
            w.append(json!({"kind":kind,"attempt":attempt,
                "start_us":t.start.saturating_sub(w.origin),"end_us":t.end.saturating_sub(w.origin),"detail":fields}));
        });
    }
    if !planned && plan.is_some() {
        write(|w| w.lost += 1);
    }
}
