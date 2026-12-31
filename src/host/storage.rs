//! Filesystem and backing-device facts for paths brokkr may use.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[path = "mountinfo.rs"]
pub(crate) mod mountinfo;

pub(crate) use mountinfo::MountId;

/// Available space on a filesystem that reports a positive capacity.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Space {
    pub available: u64,
    pub total: std::num::NonZeroU64,
}

impl Space {
    /// Compare free shares exactly. Each product of two u64 values fits in u128.
    pub(crate) fn has_lower_free_share(self, other: Self) -> bool {
        u128::from(self.available) * u128::from(other.total.get())
            < u128::from(other.available) * u128::from(self.total.get())
    }

    /// Whether two probes of one mount saw the same space. Writes move the
    /// figures between probes, while a directory under a quota of its own
    /// reports its own limit. One percent of the capacity tells them apart.
    pub(crate) fn agrees_with(self, other: Self) -> bool {
        let (total, other_total) = (self.total.get(), other.total.get());
        let slack = total.max(other_total) / 100;
        total.abs_diff(other_total) <= slack && self.available.abs_diff(other.available) <= slack
    }
}

/// The same mount can have several source or path spellings. Linux's mount
/// ID also distinguishes stacked mounts and separate bind mounts.
#[derive(Debug, Clone)]
pub(crate) struct StorageInfo {
    pub mount_id: MountId,
    pub mount_point: PathBuf,
    pub device: String,
    pub fstype: String,
    pub options: String,
    pub model: Option<String>,
    pub rotational: Option<bool>,
    pub space: Result<Space, Arc<io::Error>>,
    pub available_inodes: Option<libc::fsfilcnt_t>,
}

pub(crate) type StorageProbe = Result<StorageInfo, Arc<io::Error>>;

/// Probe each path in input order using one mount-table snapshot. A missing
/// path uses the nearest existing ancestor. Hold that inode open so mount
/// identity and free-space figures refer to the same mount.
pub(crate) fn probe_paths(paths: &[&Path]) -> Vec<StorageProbe> {
    let content = match std::fs::read("/proc/self/mountinfo") {
        Ok(content) => content,
        Err(error) => return vec![Err(Arc::new(error)); paths.len()],
    };
    let mounts: std::collections::HashMap<_, _> = mountinfo::entries(&content)
        .map(|mount| (mount.id, mount))
        .collect();
    paths
        .iter()
        .map(|path| probe_storage(path, &mounts).map_err(Arc::new))
        .collect()
}

fn probe_storage(
    path: &Path,
    mounts: &std::collections::HashMap<MountId, mountinfo::Mount<'_>>,
) -> io::Result<StorageInfo> {
    let file = pin_existing_ancestor(path)?;
    let id = mount_id(&file)?;
    let mount = mounts
        .get(&id)
        .ok_or_else(|| io::Error::other("mount is absent from the mount table snapshot"))?;
    let (model, rotational) = file
        .metadata()
        .ok()
        .and_then(|meta| block_device(meta.dev()))
        .map_or((None, None), |disk| block_device_info(&disk.node));
    // Keep the quota effects reported by fstatvfs. Separate quota queries
    // require filesystem-specific support and the identity of the billed
    // user, group or project. That cost exceeds their value for a preflight.
    let (space, available_inodes) = match statvfs(&file) {
        Ok(stats) => (statvfs_bytes(&stats), inode_availability(&stats)),
        Err(error) => (Err(error), None),
    };
    Ok(StorageInfo {
        mount_id: id,
        mount_point: mount.point.clone(),
        device: String::from_utf8_lossy(mount.source).into_owned(),
        fstype: String::from_utf8_lossy(mount.fstype).into_owned(),
        options: storage_options(mount),
        model,
        rotational,
        space: space.map_err(Arc::new),
        available_inodes,
    })
}

/// Climb past missing components only. A dangling link has an unknown
/// destination, and reporting its parent's free space could reject work
/// based on the wrong filesystem.
fn pin_existing_ancestor(path: &Path) -> io::Result<File> {
    let mut cur = path;
    loop {
        match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(cur)
        {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if cur
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                    || std::fs::symlink_metadata(cur).is_ok_and(|meta| meta.is_symlink())
                {
                    return Err(error);
                }
                cur = cur
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn mount_id(file: &File) -> io::Result<MountId> {
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor stays open and stat is a valid output buffer.
    if unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            &mut stat,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other("kernel did not report a mount ID"));
    }
    Ok(MountId(stat.stx_mnt_id))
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

fn statvfs(file: &File) -> io::Result<libc::statvfs> {
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor stays open and buf is a valid output buffer.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut buf) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

#[allow(
    clippy::unnecessary_cast,
    reason = "statvfs field widths vary by libc ABI"
)]
fn statvfs_bytes(buf: &libc::statvfs) -> io::Result<Space> {
    let fragment_size = buf.f_frsize as u64;
    let total = (buf.f_blocks as u64).saturating_mul(fragment_size);
    let total = std::num::NonZeroU64::new(total)
        .ok_or_else(|| io::Error::other("filesystem reports zero capacity"))?;
    let available = (buf.f_bavail as u64).saturating_mul(fragment_size);
    Ok(Space { available, total })
}

/// Filesystems without an inode count can report zero or an all-ones
/// sentinel. Only a finite, positive total makes zero available meaningful.
fn inode_availability(buf: &libc::statvfs) -> Option<libc::fsfilcnt_t> {
    (buf.f_files > 0 && buf.f_files < libc::fsfilcnt_t::MAX && buf.f_favail <= buf.f_files)
        .then_some(buf.f_favail)
}

fn block_device_info(disk: &Path) -> (Option<String>, Option<bool>) {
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

pub(crate) struct BlockDevice {
    pub node: PathBuf,
    pub major: u32,
    pub minor: u32,
}

/// The sysfs node for a filesystem's device number. Use a partition's
/// parent for disk facts and counters. A synthetic device has no single
/// backing disk that sysfs can identify this way.
pub(crate) fn block_device(dev: u64) -> Option<BlockDevice> {
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    if major == 0 {
        return None;
    }
    let node = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    if !node.join("partition").exists() {
        return Some(BlockDevice { node, major, minor });
    }
    let node = node.parent()?.to_path_buf();
    let (major, minor) = block_device_numbers(&node)?;
    Some(BlockDevice { node, major, minor })
}

/// Read the numbers of the sysfs block node at its current path.
pub(crate) fn block_device_numbers(node: &Path) -> Option<(u32, u32)> {
    let text = std::fs::read_to_string(node.join("dev")).ok()?;
    let (major, minor) = text.trim().split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn zero_available_inodes_requires_a_reported_total() {
        // SAFETY: statvfs is a C struct containing only integer fields.
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        assert_eq!(inode_availability(&stats), None);
        stats.f_files = libc::fsfilcnt_t::MAX;
        assert_eq!(inode_availability(&stats), None);
        stats.f_files = 100;
        assert_eq!(inode_availability(&stats), Some(0));
        stats.f_favail = 99;
        assert_eq!(inode_availability(&stats), Some(99));
        stats.f_favail = libc::fsfilcnt_t::MAX;
        assert_eq!(inode_availability(&stats), None);
    }

    #[test]
    fn missing_leaf_uses_its_mount_and_a_dangling_symlink_is_unknown() {
        let root = crate::test_scratch::SCRATCH.dir("storage", "ancestor");
        let missing = root.join("missing");
        let dangling = root.join("dangling");
        std::os::unix::fs::symlink(&missing, &dangling).unwrap();
        let probes = probe_paths(&[&root, &missing, &dangling.join("child")]);
        let root = probes[0].as_ref().unwrap();
        assert!(root.space.is_ok());
        assert_eq!(root.mount_id, probes[1].as_ref().unwrap().mount_id);
        assert!(probes[2].is_err());
    }

    #[test]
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
