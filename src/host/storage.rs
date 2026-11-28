//! Filesystem and backing-device facts for paths brokkr may use.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountEntry {
    /// The source field as read from procfs, including kernel escapes.
    device: Vec<u8>,
    mount_point: PathBuf,
    fstype: String,
    options: String,
}

/// Probe several labeled paths, returning only paths whose mount could be
/// identified.
pub(crate) fn probe_paths(paths: &[(&str, &Path)]) -> Vec<StorageInfo> {
    let mounts = read_mounts();
    paths
        .iter()
        .filter_map(|(label, path)| probe_storage(label, path, &mounts))
        .collect()
}

/// Probe the filesystem holding `path`, following symlinks and checking the
/// nearest existing ancestor. `None` means no containing mount was found; a
/// zero `total_bytes` means `statvfs` failed.
pub(crate) fn probe_path(label: &str, path: &Path) -> Option<StorageInfo> {
    probe_storage(label, path, &read_mounts())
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

fn probe_storage(label: &str, path: &Path, mounts: &[MountEntry]) -> Option<StorageInfo> {
    let existing = existing_ancestor(path)?;
    let canonical = std::fs::canonicalize(&existing).unwrap_or(existing);
    let mount = find_mount_for(&canonical, mounts)?;
    let (model, rotational) = block_device_info(&mount.device);
    let (free, total) = statvfs_bytes(&canonical).unwrap_or((0, 0));
    Some(StorageInfo {
        label: label.to_owned(),
        mount_point: mount.mount_point.clone(),
        device: String::from_utf8_lossy(&mount.device).into_owned(),
        fstype: mount.fstype.clone(),
        options: mount.options.clone(),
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

fn read_mounts() -> Vec<MountEntry> {
    let content = std::fs::read("/proc/mounts").unwrap_or_default();
    content
        .split(|&byte| byte == b'\n')
        .filter_map(parse_mount_line)
        .collect()
}

fn parse_mount_line(line: &[u8]) -> Option<MountEntry> {
    let mut parts = line
        .split(|&byte| matches!(byte, b' ' | b'\t'))
        .filter(|part| !part.is_empty());
    let device = parts.next()?.to_vec();
    let mount_bytes = unescape_mount_field(parts.next()?);
    let mount_point = PathBuf::from(OsStr::from_bytes(&mount_bytes));
    let fstype = String::from_utf8_lossy(parts.next()?).into_owned();
    let options = String::from_utf8_lossy(parts.next()?).into_owned();
    Some(MountEntry {
        device,
        mount_point,
        fstype,
        options,
    })
}

/// `/proc/mounts` encodes spaces, tabs, newlines and backslashes as octal
/// escapes (for example `\040` for space).
fn unescape_mount_field(mut bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    while let [first, rest @ ..] = bytes {
        match bytes {
            [
                b'\\',
                a @ b'0'..=b'3',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                tail @ ..,
            ] => {
                out.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                bytes = tail;
            }
            _ => {
                out.push(*first);
                bytes = rest;
            }
        }
    }
    out
}

fn find_mount_for<'a>(path: &Path, mounts: &'a [MountEntry]) -> Option<&'a MountEntry> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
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
    let bytes = unescape_mount_field(field);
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
        let mounts: Vec<_> = [
            b"root / ext4 rw 0 0".as_slice(),
            b"utf8 /caf\xc3\xa9\xc2\xa0name\\040disk ext4 rw 0 0",
            b"raw /disk\xff ext4 rw 0 0",
        ]
        .into_iter()
        .filter_map(parse_mount_line)
        .collect();
        for (path, device) in [
            (b"/caf\xc3\xa9\xc2\xa0name disk/target".as_slice(), "utf8"),
            (b"/disk\xff/target".as_slice(), "raw"),
        ] {
            let path = Path::new(OsStr::from_bytes(path));
            assert_eq!(
                find_mount_for(path, &mounts).map(|m| m.device.as_slice()),
                Some(device.as_bytes())
            );
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn device_lookup_decodes_the_kernel_source_without_losing_path_bytes() {
        let field = b"/dev/mapper/my\\040disk\\011\\012\\134\xff";
        let line = [field.as_slice(), b" /data ext4 rw 0 0"].concat();
        let mount = parse_mount_line(&line).unwrap();
        assert_eq!(mount.device.as_slice(), field);
        let path = block_device_path(&mount.device).unwrap();
        assert_eq!(
            path.as_os_str().as_bytes(),
            b"/dev/mapper/my disk\t\n\\\xff"
        );
        assert!(block_device_path(b"server:/share\\040name").is_none());
    }

    #[test]
    fn mount_escapes_must_be_octal_bytes() {
        assert_eq!(
            unescape_mount_field(br"\040\011\012\134\377").as_slice(),
            b" \t\n\\\xff"
        );
        assert_eq!(
            unescape_mount_field(br"\089\400\77").as_slice(),
            br"\089\400\77"
        );
    }
}
