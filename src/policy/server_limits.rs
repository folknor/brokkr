//! Tunable defaults for policy::server_limits, shared with the CLI policy index.

brokkr_policy::declare! {
    pub(crate) SERVER_LIMITS_POLICIES in "src/bin/results_server/main.rs" {
        pub(crate) const DEFAULT_CONNECTIONS: Count(usize) = 256;
        "Results server connection cap";
        pub(crate) const DEFAULT_IN_FLIGHT: Count(usize) = 64;
        "Results server admitted request cap";
        pub(crate) const DEFAULT_BUDGET_BYTES: Bytes(u64) = 1 << 30;
        "Results server in-flight request byte budget";
        pub(crate) const DEFAULT_QUEUE: Count(usize) = 64;
        "Results server worker queue cap";
        pub(crate) const DEFAULT_HEAD: Seconds = 10;
        "Results server request head deadline";
        pub(crate) const DEFAULT_HEAD_BUFFER_BYTES: Bytes(usize) = 64 * 1024;
        "Results server request head buffer";
        pub(crate) const DEFAULT_RESERVATION_UNIT: Bytes(u64) = 1024;
        "Results server reservation unit";
        pub(crate) const DEFAULT_ACCEPT_RETRY: Milliseconds = 100;
        "Results server accept retry delay";
        pub(crate) const DEFAULT_BODY: Seconds = 120;
        "Results server request body deadline";
        pub(crate) const DEFAULT_WAIT: Seconds = 60;
        "Results server worker reply wait";
        pub(crate) const DEFAULT_EGRESS: Seconds = 110;
        "Results server egress allowance";
    }
}
