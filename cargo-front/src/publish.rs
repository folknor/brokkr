//! Publish the stamped executable under the name its matching CLI requests.

use brokkr_build_plan::COMPATIBLE;
use std::{fs, io};

pub(super) fn install() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    publish(&exe)
}

fn publish(exe: &std::path::Path) -> io::Result<()> {
    let dir = exe.parent().ok_or(io::ErrorKind::InvalidInput)?;
    // The installer holds the global lock. A killed publisher can leave
    // either the original PID spelling or a PID with a unique suffix.
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(stage_name) && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stage = dir.join(format!(".{COMPATIBLE}.{}.{nonce}", std::process::id()));
    fs::hard_link(exe, &stage)?;
    let result = fs::rename(&stage, dir.join(COMPATIBLE));
    // A rename between links to the same inode is a no-op.
    fs::remove_file(stage).ok();
    result
}

fn stage_name(name: &str) -> bool {
    let Some((front, suffix)) = name.strip_prefix('.').and_then(|s| s.split_once('.')) else {
        return false;
    };
    let (pid, nonce) = suffix
        .split_once('.')
        .map_or((suffix, None), |(p, n)| (p, Some(n)));
    brokkr_build_plan::compatibility_name(front)
        && pid
            .parse::<u32>()
            .is_ok_and(|n| n > 0 && n.to_string() == pid)
        && nonce.is_none_or(|s| s.parse::<u128>().is_ok_and(|n| n.to_string() == s))
}

#[cfg(test)]
mod tests {
    use super::*;

    brokkr_test_scratch::declare!(SCRATCH, root = ".");

    #[test]
    fn publication_reclaims_a_stage_from_the_same_pid() -> io::Result<()> {
        let dir = SCRATCH.dir("publish", "stale");
        let exe = dir.join("brokkr-cargo");
        fs::write(&exe, "front")?;
        let stale = dir.join(format!(".{COMPATIBLE}.{}", std::process::id()));
        fs::hard_link(&exe, &stale)?;
        let unrelated = dir.join(format!(".{COMPATIBLE}.1.bak"));
        fs::write(&unrelated, "")?;
        publish(&exe)?;
        publish(&exe)?;
        assert!(unrelated.exists());
        assert!(!stale.exists());
        assert!(dir.join(COMPATIBLE).is_file());
        Ok(())
    }
}
