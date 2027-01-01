//! Publish the stamped executable under the name its matching CLI requests.

use brokkr_build_plan::COMPATIBLE;
use std::{fs, io};

pub(super) fn install() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let stage = dir.join(format!(".{COMPATIBLE}.{}", std::process::id()));
    fs::hard_link(&exe, &stage)?;
    let result = fs::rename(&stage, dir.join(COMPATIBLE));
    // A rename between links to the same inode is a no-op.
    fs::remove_file(stage).ok();
    result
}
