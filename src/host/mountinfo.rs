//! Byte-oriented reads of procfs mount records and their cgroup paths.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

pub(crate) struct Mount<'a> {
    pub(super) id: MountId,
    root: PathBuf,
    pub(crate) point: PathBuf,
    /// Original procfs spelling, including escapes, for storage reports.
    pub(crate) source: &'a [u8],
    pub(crate) fstype: &'a [u8],
    pub(crate) mount_options: &'a [u8],
    pub(crate) super_options: &'a [u8],
}

/// The kernel's mount ID within the current mount namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct MountId(pub(crate) u64);

impl Mount<'_> {
    /// Resolve a path whose cgroup namespace spelling agrees with this mount.
    /// Roots such as `/..` cannot map a path safely within the mount.
    pub(crate) fn cgroup_dir(&self, group: &Path) -> Option<PathBuf> {
        if self.fstype != b"cgroup2"
            || !clean_absolute(self.root.as_os_str().as_encoded_bytes())
            || !clean_absolute(self.point.as_os_str().as_encoded_bytes())
            || !clean_absolute(group.as_os_str().as_encoded_bytes())
        {
            return None;
        }
        let relative = group.strip_prefix(&self.root).ok()?;
        Some(self.point.join(relative))
    }

    pub(crate) fn is_read_only(&self) -> bool {
        [self.mount_options, self.super_options]
            .into_iter()
            .any(|options| matches!(options.split(|&byte| byte == b',').next(), Some(b"ro")))
    }
}

/// Read full mountinfo records, skipping unrecognized optional fields.
pub(crate) fn entries(bytes: &[u8]) -> impl Iterator<Item = Mount<'_>> {
    bytes.split(|&byte| byte == b'\n').filter_map(parse_line)
}

fn parse_line(line: &[u8]) -> Option<Mount<'_>> {
    let mut fields = line
        .split(|&byte| matches!(byte, b' ' | b'\t'))
        .filter(|field| !field.is_empty());
    let id = MountId(std::str::from_utf8(fields.next()?).ok()?.parse().ok()?);
    let root = decode_path(fields.nth(2)?)?;
    let point = decode_path(fields.next()?)?;
    let mount_options = fields.next()?;
    fields.find(|field| *field == b"-")?;
    let fstype = fields.next()?;
    let source = fields.next()?;
    let super_options = fields.next()?;
    Some(Mount {
        id,
        root,
        point,
        source,
        fstype,
        mount_options,
        super_options,
    })
}

fn decode_path(field: &[u8]) -> Option<PathBuf> {
    let path = decode_field(field);
    (path.starts_with(b"/") && !path.contains(&0)).then(|| OsString::from_vec(path).into())
}

/// Decode octal byte escapes. Leave malformed escapes in their original spelling.
pub(super) fn decode_field(mut bytes: &[u8]) -> Vec<u8> {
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

/// The unified hierarchy path in a cgroup membership file. Procfs prints it
/// relative to the reader's cgroup namespace and without mountinfo escapes.
pub(crate) fn cgroup2_path(bytes: &[u8]) -> Option<&Path> {
    let path = bytes
        .split(|&byte| byte == b'\n')
        .find_map(|line| line.strip_prefix(b"0::"))?;
    clean_absolute(path).then(|| Path::new(OsStr::from_bytes(path)))
}

fn clean_absolute(path: &[u8]) -> bool {
    path.starts_with(b"/")
        && !path.contains(&0)
        && !path
            .split(|&byte| byte == b'/')
            .any(|part| matches!(part, b"." | b".."))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn mountinfo_preserves_path_bytes_and_the_source_field() {
        let fixture = b"\
            42 21 8:1 /root\\040dir /caf\xc3\xa9\xc2\xa0disk\\011\\012\\134\xff ro,nosuid \
            shared:7 future:field - ext4 /dev/disk\\040name rw,errors=continue\n";
        let mount = entries(fixture).next().unwrap();
        assert_eq!(mount.root.as_os_str().as_bytes(), b"/root dir");
        assert_eq!(
            mount.point.as_os_str().as_bytes(),
            b"/caf\xc3\xa9\xc2\xa0disk\t\n\\\xff"
        );
        assert_eq!(mount.source, br"/dev/disk\040name");
        assert_eq!(mount.fstype, b"ext4");
        assert_eq!(mount.mount_options, b"ro,nosuid");
        assert_eq!(mount.super_options, b"rw,errors=continue");
        assert!(mount.is_read_only());
    }

    #[test]
    fn mountinfo_skips_short_records_and_resolves_only_matching_roots() {
        let fixture = b"\
            42 21 0:9 / /missing-options - cgroup2 cgroup rw\n\
            43 21 0:9 / /missing-source rw - cgroup2\n\
            44 21 0:9 / /nul\\000path rw - cgroup2 cgroup rw\n\
            45 21 0:9 /.. /outside rw - cgroup2 cgroup rw\n\
            46 21 0:9 /tenant /local\\040cg rw - cgroup2 cgroup ro\n";
        let mounts: Vec<_> = entries(fixture).collect();
        assert_eq!(mounts.len(), 2);
        let group = cgroup2_path(b"0::/tenant/leaf\n").unwrap();
        assert_eq!(mounts[0].cgroup_dir(group), None);
        assert_eq!(
            mounts[1].cgroup_dir(group).as_deref(),
            Some(Path::new("/local cg/leaf"))
        );
        assert_eq!(mounts[1].cgroup_dir(Path::new("/tenant2/leaf")), None);
        assert!(mounts[1].is_read_only());
    }

    #[test]
    fn mount_escapes_must_be_octal_bytes() {
        assert_eq!(
            decode_field(br"\040\011\012\134\377").as_slice(),
            b" \t\n\\\xff"
        );
        assert_eq!(decode_field(br"\089\400\77").as_slice(), br"\089\400\77");
        assert_eq!(decode_field(br"\134040").as_slice(), br"\040");
    }
}
