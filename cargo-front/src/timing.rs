//! Append completed intervals only if the caller left an empty timing file.

use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::OnceLock;

use brokkr_build_plan::timing::{FILE, Timing, Work, now};

static OUTPUT: OnceLock<File> = OnceLock::new();

pub fn open(directory: &Path) {
    if let Ok(file) = File::options()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join(FILE))
        && file.metadata().is_ok_and(|m| m.is_file() && m.len() == 0)
    {
        let _ignored = OUTPUT.set(file);
    }
}

pub struct Span(u64);

impl Span {
    pub fn start() -> Self {
        Self(now())
    }

    pub fn finish(self, work: Work) {
        if let Some(mut file) = OUTPUT.get()
            && let Ok(mut bytes) = serde_json::to_vec(&Timing {
                start: self.0,
                end: now(),
                work,
            })
        {
            bytes.push(b'\n');
            let _ignored = file.write_all(&bytes);
        }
    }
}
