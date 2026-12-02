//! The results server's `deploy` deadlines, caps and probe pacing.

brokkr_policy::declare! {
    pub SERVER_DEPLOY_POLICIES in "src/bin/results_server/deploy.rs" {
        pub const DEFAULT_TIMEOUT_SECS: Seconds(u64) = 300;
        "Results server deployment deadline" => "timeout_secs";
        pub const DECLARATION_TIMEOUT: Seconds = 5;
        "Results server deploy declaration read deadline";
        pub const DECLARATION_LIMIT: Bytes(u64) = 64 * 1024;
        "Results server deploy declaration size cap";
        pub const PROBE_TIMEOUT: Seconds = 10;
        "Results server deploy identity probe budget";
        pub const ANSWER_LIMIT: Bytes(u64) = 64 * 1024;
        "Results server deploy identity answer cap";
        pub const BACKOFF_FIRST: Milliseconds = 100;
        "Results server deploy initial probe backoff";
        pub const BACKOFF_MAX: Seconds = 2;
        "Results server deploy maximum probe backoff";
        pub const RESTART_POLL: Milliseconds = 50;
        "Results server deploy restart poll";
        // Give the deployment worker time to report its own deadline first.
        pub const GRACE: Seconds = 1;
        "Results server deploy stop grace";
    }
}
