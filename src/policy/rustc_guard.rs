//! Tunable defaults for policy::rustc_guard, shared with the CLI policy index.

brokkr_policy::declare! {
    pub(crate) RUSTC_GUARD_POLICIES in "src/bin/rustc_guard.rs" {
        // The only variable-length field before auth from the holder is the escaped
        // CODEX_THREAD_ID. Allow room for a Linux exec environment entry even on
        // hosts with 64 KiB pages. The reader stops at auth in ordinary records.
        pub(crate) const MAX_AUTH_PREFIX_BYTES: Bytes(u64) = 8 * 1024 * 1024;
        "Rustc guard authorization prefix cap";
    }
}
