//! Launch wire format and layout shared with the standalone no-std helper.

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
pub(crate) const PROBE_MAGIC: &[u8] = b"brokkr-launch-probe-v1\0";
pub(crate) const CWD: &[u8] = b"cwd";
pub(crate) const EXE: &[u8] = b"exe";
pub(crate) const ENV: &[u8] = b"env";
pub(crate) const SET: &[u8] = b"set";
pub(crate) const BASE: &[u8] = b"base";
pub(crate) const KEEP: &[u8] = b"keep";
pub(crate) const PIN: &[u8] = b"pin";
pub(crate) const RUNNER: &[u8] = b"runner";
pub(crate) const MERGE: &[u8] = b"merge";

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
