//! The build stamp shared by brokkr and the results server. The installer
//! writes the stamp with objcopy. Read both ELF classes and byte orders,
//! including extended section numbering. The earliest installer verified
//! its output with objcopy, which was not restricted to native ELF files.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use brokkr_paths::path as shown_path;
use brokkr_provenance as provenance;

/// The on-disk section name, also used in the installer's objcopy command.
pub const SECTION: &str = ".brokkr.build_info";
/// Opening this path keeps the running inode readable after replacement.
pub const RUNNING_EXE: &str = "/proc/self/exe";

const MAX_STAMP_LEN: usize = b"sha ".len() + 64 + b" clean y\n".len();

/// Install-time provenance for one checkout. The ELF and server formats
/// describe a completed observation as a full ID and a known clean bit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildStamp {
    commit: String,
    clean: bool,
}

impl BuildStamp {
    pub fn from_commit(commit: &[u8], clean: bool) -> Option<Self> {
        if !provenance::valid_object_id(commit) {
            return None;
        }
        Some(Self {
            commit: std::str::from_utf8(commit).ok()?.to_owned(),
            clean,
        })
    }

    /// Decode the section payload or the identity route's line. The section
    /// has a final LF, which the wire representation omits.
    pub fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let line = std::str::from_utf8(bytes).map_err(|_| "stamp is not UTF-8")?;
        let line = line.strip_suffix('\n').unwrap_or(line);
        let (commit, clean) = line
            .strip_prefix("sha ")
            .and_then(|rest| rest.split_once(" clean "))
            .ok_or("expected a stamp line of the form 'sha FULL_COMMIT clean y|n'")?;
        let clean = match clean {
            "y" => true,
            "n" => false,
            _ => return Err("stamp clean flag must be y or n"),
        };
        Self::from_commit(commit.as_bytes(), clean)
            .ok_or("stamp commit must be 40 or 64 hex digits")
    }

    pub fn commit(&self) -> &str {
        &self.commit
    }

    pub fn is_clean(&self) -> bool {
        self.clean
    }
}

impl fmt::Display for BuildStamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let commit = self.commit();
        let clean = if self.is_clean() { 'y' } else { 'n' };
        write!(f, "sha {commit} clean {clean}")
    }
}

/// The stamp of this running inode. Reopening current_exe's pathname can
/// pick up a replacement rather than the executable serving this request.
pub fn own_stamp() -> Result<Option<BuildStamp>, String> {
    file_stamp(Path::new(RUNNING_EXE))
}

/// Decode a stamp from a file without executing it.
pub fn file_stamp(path: &Path) -> Result<Option<BuildStamp>, String> {
    // Readers intentionally accept stamps both with and without the final LF.
    read_stamp_section(path)?
        .as_deref()
        .map(BuildStamp::parse)
        .transpose()
        .map_err(|e| format!("{}: {SECTION}: {e}", shown_path(path)))
}

/// Read the unique stamp's raw bytes from a path, opening it without
/// blocking on a FIFO.
fn read_stamp_section(path: &Path) -> Result<Option<Vec<u8>>, String> {
    // A FIFO at a companion path must not block before we inspect the inode.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", shown_path(path)))?;
    read_stamp_file(&mut file, path)
}

/// Read the unique stamp's raw bytes from a file already open, from its
/// start, so install can verify them exactly; `shown` names it in errors.
pub fn read_stamp_file(file: &mut std::fs::File, shown: &Path) -> Result<Option<Vec<u8>>, String> {
    let metadata = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", shown_path(shown)))?;
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", shown_path(shown)));
    }
    read_stamp(file, metadata.len()).map_err(|e| format!("{}: {e}", shown_path(shown)))
}

fn read_stamp(reader: &mut (impl Read + Seek), len: u64) -> Result<Option<Vec<u8>>, String> {
    read_section(reader, len, SECTION, MAX_STAMP_LEN)
}

/// The CLI advertises its queue restart protocol separately from the
/// installer-written checkout stamp. Never execute a candidate to probe it.
pub fn restart_info(file: &mut std::fs::File) -> Option<Vec<u8>> {
    let len = file.metadata().ok()?.len();
    read_section(file, len, ".brokkr.restart.v1", 256).ok()?
}

fn read_section(
    reader: &mut (impl Read + Seek),
    len: u64,
    name_of_section: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, String> {
    let table = SectionTable::read(reader, len)?;
    if table.names_index == 0 {
        return Ok(None);
    }
    let names = table.entry(reader, table.names_index)?;
    let names_offset = names.offset;
    let names_len = names.size;
    check_range(len, names_offset, names_len, "section name table")?;

    let mut found = None;
    let mut name = vec![0u8; name_of_section.len() + 1];
    for i in 1..table.count {
        let section = table.entry(reader, i)?;
        let offset = u64::from(section.name);
        // Read only enough name bytes to match the stamp and its terminator.
        if offset == 0 || names_len.saturating_sub(offset) < name.len() as u64 {
            continue;
        }
        read_at(reader, names_offset + offset, &mut name)?;
        if &name[..name_of_section.len()] != name_of_section.as_bytes()
            || name[name_of_section.len()] != 0
        {
            continue;
        }
        if found.is_some() {
            return Err(format!("{name_of_section} appears more than once"));
        }
        if section.kind == 8 {
            return Err(format!("{name_of_section} has no file bytes (SHT_NOBITS)"));
        }
        let Section { offset, size, .. } = section;
        let stamp_len = usize::try_from(size)
            .ok()
            .filter(|size| *size <= limit)
            .ok_or_else(|| format!("{name_of_section} is {size} bytes, more than a stamp"))?;
        check_range(len, offset, size, name_of_section)?;
        found = Some((offset, stamp_len));
    }
    found
        .map(|(offset, size)| {
            let mut bytes = vec![0; size];
            read_at(reader, offset, &mut bytes)?;
            Ok(bytes)
        })
        .transpose()
}

struct SectionTable {
    format: ElfFormat,
    offset: u64,
    stride: u64,
    count: u64,
    names_index: u64,
}

impl SectionTable {
    fn read(reader: &mut (impl Read + Seek), len: u64) -> Result<Self, String> {
        const IDENT_LEN: usize = 16;
        let mut header = [0u8; 64];
        read_at(reader, 0, &mut header[..IDENT_LEN])
            .map_err(|e| format!("cannot read an ELF header: {e}"))?;
        if &header[..4] != b"\x7fELF" {
            return Err("not an ELF file".to_owned());
        }
        if !matches!(header[4], 1 | 2) || !matches!(header[5], 1 | 2) {
            return Err("unsupported ELF class or byte order".to_owned());
        }
        let format = ElfFormat {
            wide: header[4] == 2,
            little_endian: header[5] == 1,
        };
        let (header_len, sizes_at) = if format.wide { (64, 0x3a) } else { (52, 0x2e) };
        read_at(reader, IDENT_LEN as u64, &mut header[IDENT_LEN..header_len])
            .map_err(|e| format!("cannot read an ELF header: {e}"))?;

        let offset = format.address_at(&header, 0x20, 0x28);
        let stride = u64::from(format.u16_at(&header, sizes_at));
        let mut count = u64::from(format.u16_at(&header, sizes_at + 2));
        let mut names_index = u64::from(format.u16_at(&header, sizes_at + 4));
        if offset == 0 {
            return Err("ELF file has no section headers".to_owned());
        }
        if stride < format.section_header_len() as u64 {
            return Err(format!("section header entries of {stride} bytes"));
        }
        if count == 0 || names_index == 0xffff {
            // Extended numbering stores the real values in section header 0.
            check_range(len, offset, stride, "first section header")?;
            let first = format.read_section(reader, offset)?;
            if count == 0 {
                count = first.size;
            }
            if names_index == 0xffff {
                names_index = u64::from(first.link);
            }
        }
        if count > 1 << 20 || names_index >= count {
            return Err(format!(
                "implausible section table ({count} entries, names at {names_index})"
            ));
        }
        check_range(len, offset, count * stride, "section header table")?;
        Ok(Self {
            format,
            offset,
            stride,
            count,
            names_index,
        })
    }

    fn entry(&self, reader: &mut (impl Read + Seek), index: u64) -> Result<Section, String> {
        // The table's range and callers' indexes were checked before scanning.
        self.format
            .read_section(reader, self.offset + index * self.stride)
    }
}

struct Section {
    name: u32,
    kind: u32,
    offset: u64,
    size: u64,
    link: u32,
}

struct ElfFormat {
    wide: bool,
    little_endian: bool,
}

impl ElfFormat {
    fn section_header_len(&self) -> usize {
        if self.wide { 64 } else { 40 }
    }

    fn read_section(
        &self,
        reader: &mut (impl Read + Seek),
        offset: u64,
    ) -> Result<Section, String> {
        let mut header = [0u8; 64];
        read_at(reader, offset, &mut header[..self.section_header_len()])?;
        Ok(Section {
            name: self.u32_at(&header, 0),
            kind: self.u32_at(&header, 4),
            offset: self.address_at(&header, 0x10, 0x18),
            size: self.address_at(&header, 0x14, 0x20),
            link: self.u32_at(&header, if self.wide { 0x28 } else { 0x18 }),
        })
    }

    fn u16_at(&self, b: &[u8], at: usize) -> u16 {
        let bytes = [b[at], b[at + 1]];
        if self.little_endian {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        }
    }

    fn u32_at(&self, b: &[u8], at: usize) -> u32 {
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(&b[at..at + 4]);
        if self.little_endian {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        }
    }

    fn address_at(&self, b: &[u8], narrow: usize, wide: usize) -> u64 {
        if !self.wide {
            return u64::from(self.u32_at(b, narrow));
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&b[wide..wide + 8]);
        if self.little_endian {
            u64::from_le_bytes(bytes)
        } else {
            u64::from_be_bytes(bytes)
        }
    }
}

fn check_range(len: u64, offset: u64, size: u64, what: &str) -> Result<(), String> {
    if offset.checked_add(size).is_none_or(|end| end > len) {
        return Err(format!(
            "{what} exceeds the file (offset {offset}, size {size})"
        ));
    }
    Ok(())
}

fn read_at(reader: &mut (impl Read + Seek), offset: u64, buf: &mut [u8]) -> Result<(), String> {
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| format!("cannot seek to {offset}: {e}"))?;
    reader
        .read_exact(buf)
        .map_err(|e| format!("cannot read {} bytes at {offset}: {e}", buf.len()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Cursor;

    use super::{BuildStamp, read_stamp};

    const SHA1: &[u8] = b"sha 0123456789abcdef0123456789abcdef01234567 clean y\n";
    const SHA256: &[u8] =
        b"sha 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef clean n\n";

    const PAYLOAD: usize = 64;
    const NAMES: usize = 144;
    const TABLE: usize = 192;
    const NAMES_HEADER: usize = TABLE + 64;
    const STAMP_HEADER: usize = TABLE + 128;

    // An ELF64 little-endian executable with the traditional null header,
    // a section name table and an objcopy-style PROGBITS stamp section.
    // The names and offsets are specified independently of the reader.
    fn golden_elf(stamp: &[u8]) -> Vec<u8> {
        let mut elf = vec![0; TABLE + 3 * 64];
        elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        elf[0x10..0x14].copy_from_slice(&[2, 0, 62, 0]); // ET_EXEC, EM_X86_64
        elf[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        elf[0x28..0x30].copy_from_slice(&192u64.to_le_bytes());
        elf[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
        elf[0x3a..0x40].copy_from_slice(&[64, 0, 3, 0, 1, 0]);

        elf[PAYLOAD..PAYLOAD + stamp.len()].copy_from_slice(stamp);
        let names = b"\0.shstrtab\0.brokkr.build_info\0";
        elf[NAMES..NAMES + names.len()].copy_from_slice(names);
        elf[NAMES_HEADER..NAMES_HEADER + 8].copy_from_slice(&[1, 0, 0, 0, 3, 0, 0, 0]);
        elf[NAMES_HEADER + 0x18..NAMES_HEADER + 0x20].copy_from_slice(&144u64.to_le_bytes());
        elf[NAMES_HEADER + 0x20..NAMES_HEADER + 0x28]
            .copy_from_slice(&(names.len() as u64).to_le_bytes());
        elf[STAMP_HEADER..STAMP_HEADER + 8].copy_from_slice(&[11, 0, 0, 0, 1, 0, 0, 0]);
        elf[STAMP_HEADER + 0x18..STAMP_HEADER + 0x20].copy_from_slice(&64u64.to_le_bytes());
        elf[STAMP_HEADER + 0x20..STAMP_HEADER + 0x28]
            .copy_from_slice(&(stamp.len() as u64).to_le_bytes());
        elf
    }

    fn read_fixture(elf: &[u8]) -> Result<Option<Vec<u8>>, String> {
        read_stamp(&mut Cursor::new(elf), elf.len() as u64)
    }

    #[test]
    fn historical_payloads_round_trip_and_identity_omits_the_lf() {
        for (expected, width, clean) in [(SHA1, 40, true), (SHA256, 64, false)] {
            let found = read_fixture(&golden_elf(expected)).unwrap().unwrap();
            assert_eq!(found.as_slice(), expected);
            let stamp = BuildStamp::parse(&found).unwrap();
            let wire_line = stamp.to_string();
            assert_eq!(wire_line.as_bytes(), &expected[..expected.len() - 1]);
            assert_eq!(stamp.commit().len(), width);
            assert_eq!(stamp.is_clean(), clean);
            assert_eq!(BuildStamp::parse(wire_line.as_bytes()).unwrap(), stamp);
            assert_eq!(
                BuildStamp::from_commit(stamp.commit().as_bytes(), clean),
                Some(stamp)
            );
        }
    }

    #[test]
    fn reads_a_32_bit_big_endian_elf() {
        let mut elf = golden_elf(SHA256);
        elf[4..7].copy_from_slice(&[1, 2, 1]); // ELF32, big-endian, version 1
        elf[0x10..0x18].copy_from_slice(&[0, 2, 0, 20, 0, 0, 0, 1]); // ET_EXEC, EM_PPC
        elf[0x20..0x24].copy_from_slice(&192u32.to_be_bytes());
        elf[0x24..PAYLOAD].fill(0);
        elf[0x28..0x2a].copy_from_slice(&52u16.to_be_bytes()); // e_ehsize
        elf[0x2e..0x30].copy_from_slice(&40u16.to_be_bytes()); // e_shentsize
        elf[0x30..0x32].copy_from_slice(&3u16.to_be_bytes()); // e_shnum
        elf[0x32..0x34].copy_from_slice(&1u16.to_be_bytes()); // e_shstrndx

        elf.truncate(TABLE + 3 * 40);
        elf[TABLE..].fill(0);
        let names_header = TABLE + 40;
        elf[names_header..names_header + 8].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 3]);
        elf[names_header + 0x10..names_header + 0x14].copy_from_slice(&144u32.to_be_bytes());
        elf[names_header + 0x14..names_header + 0x18].copy_from_slice(&30u32.to_be_bytes());
        let stamp_header = TABLE + 80;
        elf[stamp_header..stamp_header + 8].copy_from_slice(&[0, 0, 0, 11, 0, 0, 0, 1]);
        elf[stamp_header + 0x10..stamp_header + 0x14].copy_from_slice(&64u32.to_be_bytes());
        elf[stamp_header + 0x14..stamp_header + 0x18].copy_from_slice(&77u32.to_be_bytes());
        assert_eq!(read_fixture(&elf).unwrap().as_deref(), Some(SHA256));
    }

    #[test]
    fn extended_elf_section_count_and_name_index_are_supported() {
        let mut elf = golden_elf(SHA1);
        let names_index = 0xff00usize;
        let sections = names_index + 1;
        elf.resize(TABLE + sections * 64, 0);
        elf[0x3c..0x40].copy_from_slice(&[0, 0, 0xff, 0xff]);
        elf[TABLE + 0x20..TABLE + 0x28].copy_from_slice(&(sections as u64).to_le_bytes());
        elf[TABLE + 0x28..TABLE + 0x2c].copy_from_slice(&0xff00u32.to_le_bytes());
        elf.copy_within(NAMES_HEADER..NAMES_HEADER + 64, TABLE + names_index * 64);
        elf[NAMES_HEADER..NAMES_HEADER + 64].fill(0);
        assert_eq!(read_fixture(&elf).unwrap().as_deref(), Some(SHA1));
    }

    #[test]
    fn only_a_complete_section_name_matches() {
        let mut elf = golden_elf(SHA1);
        elf[NAMES + 11] = b'X';
        assert_eq!(read_fixture(&elf).unwrap(), None);

        let mut elf = golden_elf(SHA1);
        elf[NAMES + 11 + b".brokkr.build_info".len()] = b'X';
        elf[NAMES_HEADER + 0x20] += 1; // Include the new name's terminal NUL.
        assert_eq!(read_fixture(&elf).unwrap(), None);
    }

    #[test]
    fn duplicate_and_nobits_sections_are_unreadable() {
        let mut duplicate = golden_elf(SHA1);
        duplicate.extend_from_within(STAMP_HEADER..STAMP_HEADER + 64);
        duplicate[0x3c] = 4;
        assert!(
            read_fixture(&duplicate)
                .unwrap_err()
                .contains("more than once")
        );

        let mut nobits = golden_elf(SHA1);
        nobits[STAMP_HEADER + 4] = 8;
        assert!(read_fixture(&nobits).unwrap_err().contains("SHT_NOBITS"));
    }

    #[test]
    fn header_controlled_ranges_must_fit_the_file() {
        let elf = golden_elf(SHA1);
        assert!(read_fixture(&elf[..63]).unwrap_err().contains("ELF header"));
        assert!(
            read_fixture(&elf[..elf.len() - 1])
                .unwrap_err()
                .contains("section header table exceeds the file")
        );
        for (field, location) in [
            (0x28, "section header table"),
            (NAMES_HEADER + 0x20, "section name table"),
            (STAMP_HEADER + 0x18, ".brokkr.build_info"),
        ] {
            let mut malformed = elf.clone();
            malformed[field..field + 8].copy_from_slice(&u64::MAX.to_le_bytes());
            let error = read_fixture(&malformed).unwrap_err();
            assert!(error.contains(location), "{error}");
            assert!(error.contains("exceeds the file"), "{error}");
        }

        let mut oversized = elf;
        oversized[STAMP_HEADER + 0x20..STAMP_HEADER + 0x28].copy_from_slice(&78u64.to_le_bytes());
        assert!(
            read_fixture(&oversized)
                .unwrap_err()
                .contains("more than a stamp")
        );
    }

    #[test]
    fn malformed_payloads_have_no_commit_or_dirt() {
        for raw in [
            &b""[..],
            b"sha ffffffff clean y",
            b"sha g123456789abcdef0123456789abcdef01234567 clean y",
            b"sha 0123456789abcdef0123456789abcdef01234567",
            b"sha 0123456789abcdef0123456789abcdef01234567 clean ?",
            b"sha 0123456789abcdef0123456789abcdef01234567 clean y trailing",
            b"sha  0123456789abcdef0123456789abcdef01234567 clean y",
            b"sha 0123456789abcdef0123456789abcdef01234567 clean y\r\n",
            b"sha 0123456789abcdef0123456789abcdef01234567 clean y\n\n",
            b"sha \xff clean n",
        ] {
            let found = read_fixture(&golden_elf(raw)).unwrap().unwrap();
            assert!(BuildStamp::parse(&found).is_err(), "{raw:?}");
        }
    }
}
