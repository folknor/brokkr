//! Filesystem and backing-device facts for paths brokkr may use.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[path = "mountinfo.rs"]
pub(crate) mod mountinfo;

/// Refuse a filesystem when less than this share of its size is available.
pub(crate) const MIN_FREE_PERCENT: u64 = 5;

/// Probed details for the filesystem holding a configured path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StorageInfo {
    pub label: String,
    /// Keep the kernel path bytes for matching and deduplication.
    pub mount_point: PathBuf,
    pub device: String,
    pub fstype: String,
    pub options: String,
    pub model: Option<String>,
    pub rotational: Option<bool>,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Probe several labeled paths, returning only paths whose mount could be
/// identified.
pub(crate) fn probe_paths(paths: &[(&str, &Path)]) -> Vec<StorageInfo> {
    let content = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    let mounts: Vec<_> = mountinfo::entries(&content).collect();
    paths
        .iter()
        .filter_map(|(label, path)| probe_storage(label, path, &mounts))
        .collect()
}

/// Probe the filesystem holding `path`, following symlinks and checking the
/// nearest existing ancestor. `None` means no containing mount was found; a
/// zero `total_bytes` means `statvfs` failed.
pub(crate) fn probe_path(label: &str, path: &Path) -> Option<StorageInfo> {
    let content = std::fs::read("/proc/self/mountinfo").ok()?;
    let mounts: Vec<_> = mountinfo::entries(&content).collect();
    probe_storage(label, path, &mounts)
}

/// True when `free` is below [`MIN_FREE_PERCENT`] of `total`. A zero total
/// means the size could not be read, which fails open.
pub(crate) fn is_low(free: u64, total: u64) -> bool {
    total > 0 && u128::from(free) * 100 < u128::from(total) * u128::from(MIN_FREE_PERCENT)
}

/// `free` as a percentage of a nonzero `total`, for display.
#[allow(clippy::cast_precision_loss)] // a display percentage
pub(crate) fn percent(free: u64, total: u64) -> f64 {
    free as f64 * 100.0 / total as f64
}

fn probe_storage(label: &str, path: &Path, mounts: &[mountinfo::Mount<'_>]) -> Option<StorageInfo> {
    let existing = existing_ancestor(path)?;
    let canonical = std::fs::canonicalize(&existing).unwrap_or(existing);
    let mount = find_mount_for(&canonical, mounts)?;
    let (model, rotational) = block_device_info(mount.source);
    let (free, total) = statvfs_bytes(&canonical).unwrap_or((0, 0));
    Some(StorageInfo {
        label: label.to_owned(),
        mount_point: mount.point.clone(),
        device: String::from_utf8_lossy(mount.source).into_owned(),
        fstype: String::from_utf8_lossy(mount.fstype).into_owned(),
        options: storage_options(mount),
        model,
        rotational,
        free_bytes: free,
        total_bytes: total,
    })
}

/// The nearest ancestor of `path` that exists, `path` itself included. Only a
/// missing component is climbed past: one that cannot be read (a permission,
/// a symlink loop) is `None`, unavailable, rather than a parent on what may
/// be another filesystem.
fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur: &Path = path;
    loop {
        match std::fs::metadata(cur) {
            Ok(_) => return Some(cur.to_path_buf()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => cur = cur.parent()?,
            Err(_) => return None,
        }
    }
}

/// Keep one effective access mode, followed by both sets of mount options.
fn storage_options(mount: &mountinfo::Mount<'_>) -> String {
    let mut options = String::from(if mount.is_read_only() { "ro" } else { "rw" });
    for field in [mount.mount_options, mount.super_options] {
        if let Some(comma) = field.iter().position(|&byte| byte == b',') {
            options.push_str(&String::from_utf8_lossy(&field[comma..]));
        }
    }
    options
}

fn find_mount_for<'a, 'b>(
    path: &Path,
    mounts: &'a [mountinfo::Mount<'b>],
) -> Option<&'a mountinfo::Mount<'b>> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.point))
        .max_by_key(|m| m.point.as_os_str().len())
}

fn statvfs_bytes(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut buf) } != 0 {
        return None;
    }
    let frsize = buf.f_frsize as u64;
    let total = (buf.f_blocks as u64).saturating_mul(frsize);
    let free = (buf.f_bavail as u64).saturating_mul(frsize);
    Some((free, total))
}

fn block_device_info(device: &[u8]) -> (Option<String>, Option<bool>) {
    let Some(disk) = block_device_path(device).and_then(|path| whole_disk(&path)) else {
        return (None, None);
    };
    let model = std::fs::read_to_string(disk.join("device/model"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let rotational = std::fs::read_to_string(disk.join("queue/rotational"))
        .ok()
        .and_then(|s| match s.trim() {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        });
    (model, rotational)
}

/// Decode the path for lookup. Keep the procfs spelling in the report so
/// embedded whitespace does not split a storage row.
fn block_device_path(field: &[u8]) -> Option<PathBuf> {
    let bytes = mountinfo::decode_field(field);
    bytes
        .starts_with(b"/dev/")
        .then(|| PathBuf::from(OsStr::from_bytes(&bytes)))
}

/// The sysfs node for a block device, following an alias such as a path
/// under `/dev/mapper`. A partition uses its parent node, as identified by
/// sysfs, so digits in a disk's name never imply that it is a partition.
fn whole_disk(device: &Path) -> Option<PathBuf> {
    let dev = std::fs::canonicalize(device).ok()?;
    let node = std::fs::canonicalize(Path::new("/sys/class/block").join(dev.file_name()?)).ok()?;
    if node.join("partition").exists() {
        node.parent().map(Path::to_path_buf)
    } else {
        Some(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_lookup_preserves_raw_path_bytes() {
        let fixture = b"\
            1 0 8:1 / / rw - ext4 root rw\n\
            2 1 8:1 /bind /caf\xc3\xa9\xc2\xa0name\\040disk rw - ext4 utf8 rw\n\
            3 1 8:2 / /disk\xff rw - ext4 raw rw\n";
        let mounts: Vec<_> = mountinfo::entries(fixture).collect();
        for (path, device) in [
            (b"/caf\xc3\xa9\xc2\xa0name disk/target".as_slice(), "utf8"),
            (b"/disk\xff/target".as_slice(), "raw"),
        ] {
            let path = Path::new(OsStr::from_bytes(path));
            assert_eq!(
                find_mount_for(path, &mounts).map(|m| m.source),
                Some(device.as_bytes())
            );
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn device_lookup_decodes_the_kernel_source_without_losing_path_bytes() {
        let field = b"/dev/mapper/my\\040disk\\011\\012\\134\xff";
        let line = [b"1 0 8:1 / /data rw - ext4 ".as_slice(), field, b" rw"].concat();
        let mount = mountinfo::entries(&line).next().unwrap();
        assert_eq!(mount.source, field);
        let path = block_device_path(mount.source).unwrap();
        assert_eq!(
            path.as_os_str().as_bytes(),
            b"/dev/mapper/my disk\t\n\\\xff"
        );
        assert!(block_device_path(b"server:/share\\040name").is_none());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn storage_options_include_both_sets_and_one_effective_mode() {
        for fixture in [
            b"1 0 8:1 /bind /data ro,nosuid - ext4 /dev/sda rw,errors=remount-ro".as_slice(),
            b"1 0 8:1 /bind /data rw,nosuid - ext4 /dev/sda ro,errors=remount-ro",
        ] {
            let mount = mountinfo::entries(fixture).next().unwrap();
            assert_eq!(storage_options(&mount), "ro,nosuid,errors=remount-ro");
        }
    }
}
