//! Cargo's decoding of a flags environment value into arguments, the one
//! codec for `RUSTFLAGS` / `RUSTDOCFLAGS` and their `CARGO_ENCODED_` forms.
//!
//! Dependency-free so the bench store, which reaches no other brokkr module,
//! can include it by path; `src/rustflags.rs` uses that one copy, so what a
//! build composed and what the store judges it handed cargo are read by one
//! rule.

pub(crate) const RUSTFLAGS: &str = "RUSTFLAGS";
pub(crate) const ENCODED_RUSTFLAGS: &str = "CARGO_ENCODED_RUSTFLAGS";
pub(crate) const BUILD_CONFIG: &str = "build.rustflags";
pub(crate) const TARGET_CONFIG: &str = "target.\"cfg(all())\".rustflags";

const ENCODED_SEPARATOR: char = '\u{1f}';

/// Why a rustflags token cannot travel to rustc: cargo's encoded form
/// separates tokens with 0x1f, and no environment value holds a NUL.
pub(crate) fn token_problem(token: &str) -> Option<&'static str> {
    if token.is_empty() {
        Some("is empty")
    } else if token.contains('\0') {
        Some("holds a NUL")
    } else if token.contains(ENCODED_SEPARATOR) {
        Some("holds 0x1f, cargo's encoded-flags separator")
    } else {
        None
    }
}

pub(crate) fn encode_flags(tokens: &[String]) -> String {
    tokens.join(&ENCODED_SEPARATOR.to_string())
}

/// A `CARGO_ENCODED_*` value: an empty value is no arguments; otherwise every
/// 0x1f-separated field is one, empty fields included.
pub(crate) fn decode_encoded_flags(value: &str) -> Vec<String> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split(ENCODED_SEPARATOR).map(str::to_owned).collect()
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
