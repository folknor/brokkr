//! Cargo's decoding of a flags environment value into arguments, the one
//! codec for `RUSTFLAGS` / `RUSTDOCFLAGS` and their `CARGO_ENCODED_` forms.
//!
//! Dependency-free so the bench store, which reaches no other brokkr module,
//! can include it by path; `src/rustflags.rs` uses that one copy, so what a
//! build composed and what the store judges it handed cargo are read by one
//! rule.

/// A `CARGO_ENCODED_*` value: an empty value is no arguments; otherwise every
/// 0x1f-separated field is one, empty fields included.
pub(crate) fn decode_encoded_flags(value: &str) -> Vec<String> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split('\u{1f}').map(str::to_owned).collect()
    }
}

/// A plain value: split on spaces only, each piece trimmed, empty pieces
/// dropped. A tab or other whitespace inside a piece stays in it.
pub(crate) fn decode_plain_flags(value: &str) -> Vec<String> {
    value
        .split(' ')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}
