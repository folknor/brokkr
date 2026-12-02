//! The `auth` line on the permanent lock inode: the holder writes it, the
//! rustc guard reads it under its shared compile lease. Both ends of the
//! format live here so they cannot drift apart.

use std::fs::File;
use std::io::{self, BufRead as _, BufReader, Read};
use std::os::unix::fs::FileExt as _;

use crate::AuthHash;
use crate::protocol::AUTH_KEY;

brokkr_policy::declare! {
    pub AUTH_POLICIES in "crates/lock/src/auth.rs" {
        // A reader budget. The holder writes one short line, but the reader
        // takes the first `auth` field wherever it falls, so the cap bounds
        // the scan rather than the expected record.
        const MAX_AUTH_PREFIX_BYTES: Bytes(u64) = 8 * 1024 * 1024;
        "Rustc guard authorization prefix cap";
    }
}

/// Replace the inode's contents with one `auth=` line: the hash, or empty
/// while no capability is live. The caller owns when each state is
/// published; a truncation failure can follow a successful write.
pub fn write(file: &File, auth: Option<&AuthHash>) -> io::Result<()> {
    let line = format!("{AUTH_KEY}={}\n", auth.map_or("", AuthHash::as_str));
    file.write_all_at(line.as_bytes(), 0)?;
    file.set_len(line.len() as u64)
}

/// Why [`read`] could not produce a capability hash.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// A line was cut off by the reader budget, so the field could not be
    /// established either way.
    PrefixLimit,
    Encoding,
    MissingField,
    InvalidHash,
}

/// The published capability hash, or `None` for an explicitly empty field.
///
/// Reads from the reader's current position. The first line whose key is
/// `auth` decides, even when its value is empty or invalid. An unterminated
/// last line below the budget still counts.
pub fn read(reader: impl Read) -> Result<Option<AuthHash>, ReadError> {
    let mut reader = BufReader::with_capacity(1024, reader.take(MAX_AUTH_PREFIX_BYTES));
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line).map_err(ReadError::Io)?;
        if !line.ends_with(b"\n") && reader.get_ref().limit() == 0 {
            return Err(ReadError::PrefixLimit);
        }
        if line.is_empty() {
            return Err(ReadError::MissingField);
        }
        let text = std::str::from_utf8(&line).map_err(|_| ReadError::Encoding)?;
        if let Some((key, value)) = text.lines().next().and_then(|line| line.split_once('='))
            && key == AUTH_KEY
        {
            return if value.is_empty() {
                Ok(None)
            } else {
                AuthHash::parse(value)
                    .map(Some)
                    .ok_or(ReadError::InvalidHash)
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash() -> AuthHash {
        AuthHash::parse("0123456789abcdef0123456789abcdef").unwrap_or_else(|| unreachable!())
    }

    #[test]
    fn an_empty_field_is_none_and_a_hash_round_trips() {
        assert!(matches!(read(&b"auth=\n"[..]), Ok(None)));
        let hash = hash();
        let line = format!("auth={}\n", hash.as_str());
        assert!(matches!(read(line.as_bytes()), Ok(Some(read)) if read == hash));
    }

    #[test]
    fn the_first_auth_field_decides_after_other_fields() {
        let line = format!("pid=1\nauth=\nauth={}\n", hash().as_str());
        assert!(matches!(read(line.as_bytes()), Ok(None)));
        assert!(matches!(
            read(&b"auth=nope\nauth=\n"[..]),
            Err(ReadError::InvalidHash)
        ));
    }

    #[test]
    fn an_unterminated_last_line_counts() {
        assert!(matches!(read(&b"pid=1\nauth="[..]), Ok(None)));
    }

    #[test]
    fn a_record_without_the_field_is_missing_it() {
        assert!(matches!(
            read(&b"pid=1\n"[..]),
            Err(ReadError::MissingField)
        ));
        assert!(matches!(read(&b""[..]), Err(ReadError::MissingField)));
    }

    #[test]
    fn non_utf8_is_an_encoding_error() {
        assert!(matches!(read(&b"\xff\n"[..]), Err(ReadError::Encoding)));
    }

    #[test]
    fn a_line_cut_by_the_budget_is_a_prefix_limit() {
        let mut record = vec![b'x'; usize::try_from(MAX_AUTH_PREFIX_BYTES).unwrap_or(usize::MAX)];
        record.extend_from_slice(b"\nauth=\n");
        assert!(matches!(read(&record[..]), Err(ReadError::PrefixLimit)));
        // A newline on the last permitted byte still ends a whole line.
        let fill = usize::try_from(MAX_AUTH_PREFIX_BYTES).unwrap_or(usize::MAX) - b"auth=\n".len();
        let mut record = vec![b'x'; fill - 1];
        record.extend_from_slice(b"\nauth=\n");
        assert!(matches!(read(&record[..]), Ok(None)));
    }
}
