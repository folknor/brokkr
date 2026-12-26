//! Launch wire format and layout shared with the standalone no-std helper,
//! and the helper's platform and executable contract, which `build.rs`
//! enforces before brokkr embeds it.

#[path = "sha256.rs"]
pub(crate) mod sha256;

/// The targets the helper implements, in words, for refusals.
#[allow(dead_code, reason = "only a build without the helper refuses with it")]
pub(crate) const HELPER_PLATFORM: &str = "64-bit little-endian Linux on x86_64 or aarch64";

/// Whether the helper implements a target, from Cargo's `CARGO_CFG_TARGET_*`
/// values. The helper source holds the same rule as a `compile_error!`, so a
/// gate that admitted more would fail the build rather than embed a helper
/// with the wrong syscall numbers or layouts (x32 and ILP32 share an arch
/// name with the 64-bit ABIs; `aarch64_be` shares one with the little-endian).
#[allow(dead_code, reason = "build.rs gates on it; the crate only tests it")]
pub(crate) fn helper_supported(os: &str, arch: &str, pointer_width: &str, endian: &str) -> bool {
    os == "linux"
        && matches!(arch.as_bytes(), b"x86_64" | b"aarch64")
        && pointer_width == "64"
        && endian == "little"
}

/// What is wrong with a built helper, or `Ok` when it is a static,
/// fixed-address ELF executable for `arch` with no interpreter and no
/// dynamic section, so a target's `LD_PRELOAD` or loader path cannot run
/// code inside it, and whose entry point lies in file-backed executable code.
#[allow(
    dead_code,
    reason = "build.rs checks the helper; the crate only tests it"
)]
pub(crate) fn check_helper_elf(elf: &[u8], arch: &str) -> Result<(), &'static str> {
    const EHDR: usize = 64;
    const PHENT: usize = 56;
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const PF_X: u32 = 1;
    fn bytes<const N: usize>(elf: &[u8], at: usize) -> Option<[u8; N]> {
        elf.get(at..at.checked_add(N)?)?.try_into().ok()
    }
    let u16_at = |at| {
        bytes::<2>(elf, at)
            .map(u16::from_le_bytes)
            .ok_or("truncated")
    };
    let u32_at = |at| {
        bytes::<4>(elf, at)
            .map(u32::from_le_bytes)
            .ok_or("truncated")
    };
    let u64_at = |at| {
        bytes::<8>(elf, at)
            .map(u64::from_le_bytes)
            .ok_or("truncated")
    };
    let size = |v: u64| usize::try_from(v).map_err(|_| "a size does not fit");
    if elf.len() < EHDR || elf[..4] != b"\x7fELF"[..] {
        return Err("not an ELF file");
    }
    if elf[4] != 2 || elf[5] != 1 || elf[6] != 1 || u32_at(0x14)? != 1 {
        return Err("not a 64-bit little-endian ELF of the current version");
    }
    if u16_at(0x10)? != 2 {
        return Err("not a fixed-address executable (ET_EXEC)");
    }
    let machine = match arch {
        "x86_64" => 62,
        "aarch64" => 183,
        _ => return Err("no machine is known for the target architecture"),
    };
    if u16_at(0x12)? != machine {
        return Err("built for another machine than the target");
    }
    let entry = u64_at(0x18)?;
    let phoff = size(u64_at(0x20)?)?;
    let phnum = usize::from(u16_at(0x38)?);
    if usize::from(u16_at(0x36)?) != PHENT {
        return Err("unexpected program header size");
    }
    let table_end = phnum
        .checked_mul(PHENT)
        .and_then(|n| n.checked_add(phoff))
        .ok_or("program headers overflow")?;
    if table_end > elf.len() {
        return Err("program headers lie outside the file");
    }
    let mut entry_mapped = false;
    for i in 0..phnum {
        let at = phoff + i * PHENT;
        match u32_at(at)? {
            PT_INTERP => return Err("it names an ELF interpreter"),
            PT_DYNAMIC => return Err("it has a dynamic section"),
            PT_LOAD => {
                let flags = u32_at(at + 4)?;
                let offset = u64_at(at + 8)?;
                let vaddr = u64_at(at + 0x10)?;
                let filesz = u64_at(at + 0x20)?;
                let memsz = u64_at(at + 0x28)?;
                if filesz > memsz {
                    return Err("a load segment is larger in the file than in memory");
                }
                let file_end = offset
                    .checked_add(filesz)
                    .ok_or("a load segment overflows")?;
                if size(file_end)? > elf.len() {
                    return Err("a load segment lies outside the file");
                }
                vaddr
                    .checked_add(memsz)
                    .ok_or("a load segment overflows memory")?;
                if flags & PF_X != 0 && entry.checked_sub(vaddr).is_some_and(|d| d < filesz) {
                    entry_mapped = true;
                }
            }
            _ => {}
        }
    }
    if !entry_mapped {
        return Err("its entry point is not in file-backed executable code");
    }
    Ok(())
}

/// The helper uses this basename for plan and probe modes. A copy under
/// another name is a peer launcher.
pub(crate) const HELPER_NAME: &str = "brokkr-launch";
pub(crate) const PLAN_MODE: &str = "--plan";
pub(crate) const PROBE_MODE: &str = "--probe";
pub(crate) const PEER_DIR: &str = ".brokkr-launch";
pub(crate) const PEER_ALTERNATE_DIR: &str = ".brokkr-peer";
pub(crate) const PEER_NAME: &str = "peer";
pub(crate) const PEER_PLAN_SUFFIX: &str = ".brokkr-plan";
pub(crate) const RECEIPT_SUFFIX: &str = ".receipt";

pub(crate) const PLAN_MAGIC: &[u8] = b"brokkr-launch-plan-v1\0";
pub(crate) const PROBE_MAGIC: &[u8] = b"brokkr-launch-probe-v3\0";
pub(crate) const CWD: &[u8] = b"cwd";
pub(crate) const EXE: &[u8] = b"exe";
pub(crate) const PROBE_END: &[u8] = b"end";
pub(crate) const PROBE_IDENTITY: &[u8] = b"identity";
pub(crate) const ENV: &[u8] = b"env";
pub(crate) const SET: &[u8] = b"set";
pub(crate) const BASE: &[u8] = b"base";
pub(crate) const KEEP: &[u8] = b"keep";
pub(crate) const PIN: &[u8] = b"pin";
pub(crate) const RUNNER: &[u8] = b"runner";
pub(crate) const MERGE: &[u8] = b"merge";

/// The device, inode and SHA-256 of the executable opened by the probe.
pub(crate) struct ProbeIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) digest: [u8; 32],
}

impl ProbeIdentity {
    // A single NUL-free field. Integers use big-endian byte order.
    const SIZE: usize = 48;

    #[allow(dead_code)] // The standalone helper writes these records.
    pub(crate) fn encode(&self) -> [u8; Self::SIZE * 2] {
        let mut bytes = [0; Self::SIZE];
        bytes[..8].copy_from_slice(&self.device.to_be_bytes());
        bytes[8..16].copy_from_slice(&self.inode.to_be_bytes());
        bytes[16..].copy_from_slice(&self.digest);
        let mut encoded = [0; Self::SIZE * 2];
        let (pairs, _) = encoded.as_chunks_mut::<2>();
        let hex = b"0123456789abcdef";
        for (pair, byte) in pairs.iter_mut().zip(bytes) {
            *pair = [hex[usize::from(byte >> 4)], hex[usize::from(byte & 15)]];
        }
        encoded
    }

    pub(crate) fn decode(encoded: &[u8]) -> Option<Self> {
        if encoded.len() != Self::SIZE * 2 {
            return None;
        }
        let digit = |byte| match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        };
        let (pairs, _) = encoded.as_chunks::<2>();
        let mut bytes = [0; Self::SIZE];
        for (byte, &[hi, lo]) in bytes.iter_mut().zip(pairs) {
            *byte = digit(hi)? << 4 | digit(lo)?;
        }
        Some(Self {
            device: u64::from_be_bytes(bytes[..8].try_into().ok()?),
            inode: u64::from_be_bytes(bytes[8..16].try_into().ok()?),
            digest: bytes[16..].try_into().ok()?,
        })
    }
}

pub(crate) const RECEIPT_ARRIVED: &[u8] = b"arrived\n";
pub(crate) const RECEIPT_EXEC: &[u8] = b"exec\n";
pub(crate) const RECEIPT_FAILED: &[u8] = b"failed\n";
pub(crate) const SETUP_FAILURE: u8 = b's';
pub(crate) const EXEC_FAILURE: u8 = b'x';

const FAILURE_SOCKET_PREFIX: &[u8] = b"brokkr-launch-";
pub(crate) const FAILURE_SOCKET_LEN: usize = FAILURE_SOCKET_PREFIX.len() + 32;

/// The abstract Linux socket name derived from a brokkr-owned plan name.
pub(crate) fn failure_socket_name(plan: &[u8]) -> Option<[u8; FAILURE_SOCKET_LEN]> {
    let token = plan
        .rsplit(|&byte| byte == b'/')
        .next()?
        .strip_suffix(b".plan")?;
    if token.len() != 32 || !token.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut name = [0; FAILURE_SOCKET_LEN];
    name[..FAILURE_SOCKET_PREFIX.len()].copy_from_slice(FAILURE_SOCKET_PREFIX);
    name[FAILURE_SOCKET_PREFIX.len()..].copy_from_slice(token);
    Some(name)
}

/// Linux's ceiling on argv and envp, including pointers and strings.
pub(crate) const EXEC_BUDGET: usize = 6 * 1024 * 1024;
/// Room for a peer's two environments, plus the paths and tags.
pub(crate) const PLAN_MAX: usize = 2 * EXEC_BUDGET + 64 * 1024;

/// An environment key in a NUL-free token. Callers writing raw bytes also
/// check for NUL before framing the token.
pub(crate) fn valid_env_key(key: &[u8]) -> bool {
    !key.is_empty() && !key.contains(&b'=')
}

/// Split a NUL-free OS environment token at its first `=`. Keys are nonempty
/// and values may be empty. Both may contain non-UTF-8 bytes. The caller
/// decides how to handle malformed tokens or repeated keys at its boundary.
pub(crate) fn split_env_assignment(entry: &[u8]) -> Option<(&[u8], &[u8])> {
    let equal = entry.iter().position(|&byte| byte == b'=')?;
    (equal != 0).then_some((&entry[..equal], &entry[equal + 1..]))
}

#[derive(Debug)]
pub(crate) enum RecordError {
    Magic,
    Truncated,
}

/// Strip the magic and split the NUL-terminated body, preserving empty values.
pub(crate) fn tokens<'a>(
    bytes: &'a [u8],
    magic: &[u8],
) -> Result<impl Iterator<Item = &'a [u8]>, RecordError> {
    let body = bytes.strip_prefix(magic).ok_or(RecordError::Magic)?;
    let empty = body.is_empty();
    let body = if empty {
        body
    } else {
        body.strip_suffix(&[0]).ok_or(RecordError::Truncated)?
    };
    let mut parts = body.split(|&byte| byte == 0);
    if empty {
        parts.next();
    }
    Ok(parts)
}
