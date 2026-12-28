//! Run, request and invocation ids: a UUIDv4 spelled as 32 lowercase hex
//! digits, and its fixed eight-character form for a label no command takes. An
//! id a user may type back is shortened by `crate::bench::run_ids`.

use crate::error::DevError;

/// Generate a UUIDv4 as 32 hex chars (no dashes).
pub(crate) fn generate_uuid() -> Result<String, DevError> {
    Ok(uuid_v4(brokkr_lock::identity_bytes()?))
}

fn uuid_v4(mut bytes: [u8; 16]) -> String {
    // Set version 4.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    // Set variant 1.
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!("{:032x}", u128::from_be_bytes(bytes))
}

/// The shortest an id is cut to.
pub(crate) const SHORT_LEN: usize = 8;

/// The first eight characters of an id, whatever its spelling.
pub(crate) fn short_uuid(uuid: &str) -> String {
    uuid.chars().take(SHORT_LEN).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_uuid_keeps_the_stored_spelling_and_bit_layout() {
        let bytes = [0, 1, 2, 3, 4, 5, 0xff, 7, 0xff, 9, 10, 11, 12, 13, 14, 15];
        assert_eq!(uuid_v4(bytes), "0001020304054f07bf090a0b0c0d0e0f");
    }

    #[test]
    fn short_uuid_takes_eight_characters() {
        assert_eq!(short_uuid("abcdef1234567890abcdef1234567890"), "abcdef12");
        assert_eq!(short_uuid("12345678"), "12345678");
        assert_eq!(short_uuid("abc"), "abc");
        assert_eq!(short_uuid("1234567\u{e9}abc"), "1234567\u{e9}");
        assert_eq!(short_uuid(""), "");
    }
}
