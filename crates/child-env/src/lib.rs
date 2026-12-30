//! Names and policy sets for the child environment. The brokkr CLI and
//! the standalone rustc guard share this catalogue. Each launch engine still
//! decides when to render its policy and how to pass it to the child.

pub const BROKKR_PREFIX: &str = "BROKKR_";
pub const HOTPATH_PREFIX: &str = "HOTPATH_";

// The hold stamps a nonce if it owns one. Without a hold, inheritance is
// allowed, but only a matching, nonempty canonical nonce admits compilation.
pub const CAPABILITY_ENV: &str = "BROKKR_HOLD_NONCE";
// Stamped empty with every owned nonce. Keep the child environment for an
// absolute HOME, including the sweep refusal and nextest filter policies.
pub const HOLD_HOME_ENV: &str = "BROKKR_HOLD_HOME";
pub const HOLD_CWD_ENV: &str = "BROKKR_HOLD_CWD";
// The guard stamps 1 on a compiler holding a lease. Any nonempty inherited
// value prevents a nested brokkr from taking a fresh hold against that lease.
pub const LEASE_MARKER_ENV: &str = "BROKKR_COMPILE_LEASE";
// Every script check carries 1, with or without a hold. The guard refuses the
// compiles of a process that has it, and a brokkr that has it takes no lock.
// Any nonempty value counts.
pub const SCRIPT_CHECK_ENV: &str = "BROKKR_SCRIPT_CHECK";
// The command of a `brokkr lock run` carries 1 in place of the hold's nonce,
// under the same two rules: no compiles, and no lock for a brokkr beneath it.
// Any nonempty value counts.
pub const LOCK_RUN_ENV: &str = "BROKKR_LOCK_RUN";
// The guard accepts any nonempty value as the operator's escape hatch.
// brokkr never stamps the key. Normal environment inheritance applies.
// Only the standalone guard reads it.
pub const CARGO_OVERRIDE_ENV: &str = "BROKKR_CARGO";
// The hold policy stamps 0 even without a hold, so Cargo probes rustc again.
// An existing Cargo cache entry can replay a refusal without spawning a guard.
pub const RUSTC_INFO_CACHE_ENV: &str = "CARGO_CACHE_RUSTC_INFO";

// The spawn policy stamps <acquisition id>.<sequence> under a hold and
// preserves the existing value otherwise. Empty is not a cohort.
pub const EXEC_ENV: &str = "BROKKR_EXEC";
// Test and reserved launches stamp the orphan reaper's run token when one
// is registered. Descendants inherit it. An empty token names no run.
pub const TEST_RUN_ENV: &str = "BROKKR_TEST_RUN";
// Serve stamps a generation token on the server and its peer. Presence
// blocks nesting, even if empty. The reaper matches the exact token.
pub const SERVE_ENV: &str = "BROKKR_SERVE";
// A stack operation stamps its operation id on each once step it launches
// and on that step's peers. It is the carrier mark a successor sweeps, and
// how a stack lifecycle command recognises it runs under the operation.
pub const STACK_OP_ENV: &str = "BROKKR_STACK_OP";

// The measured child reads the FIFO path under the sidecar emitter protocol.
// Bench supplies a fresh path per call. Startup removes inherited FIFO and
// harness attachment paths, including empty values.
pub const MARKER_FIFO_ENV: &str = "BROKKR_MARKER_FIFO";
pub const HARNESS_ARTEFACT_DIR_ENV: &str = "BROKKR_HARNESS_ARTEFACT_DIR";
pub const INVOCATION_ENV: &[&str] = &[MARKER_FIFO_ENV, HARNESS_ARTEFACT_DIR_ENV];

// Exactly 1 lets any command that takes the global lock wait ahead of the
// ordinary queued ones. Startup takes it out of the environment, so it speaks
// for this invocation alone and a command under `lock run` never sees it.
// Deliberately in no doc, help or output.
pub const QUEUE_FIRST_ENV: &str = "BROKKR_QUEUE_FIRST";

// Cargo passes the harness shim its socket path and, for a strict session,
// a strictness flag. An empty socket path fails to connect. Any present
// strictness value, including empty or 0, selects strict mode. Presence
// semantics here, for BROKKR_SERVE and the nonempty BROKKR_CARGO hatch are
// kept deliberately: each fails toward the safer side, and a value rule would
// change what inherited environments do today. A session whose build is held
// to a gate also passes a gated flag, presence-based the same way: a gated
// shim, like a strict one, never runs its program without a verdict.
pub const HARNESS_SOCKET_ENV: &str = "BROKKR_HARNESS_SOCKET";
pub const HARNESS_STRICT_ENV: &str = "BROKKR_HARNESS_STRICT";
pub const HARNESS_GATED_ENV: &str = "BROKKR_HARNESS_GATED";
pub const RUSTDOC_ENV: &str = "RUSTDOC";
pub const RUNNER_ENV_PREFIX: &str = "CARGO_TARGET_";
pub const RUNNER_ENV_SUFFIX: &str = "_RUNNER";
// The shim removes its three keys and RUSTDOC when it execs the real tool, so
// the doctest runtool rustdoc launches after its own admission keeps the
// ungated permissive fallback.
// RUSTDOC goes regardless of value, deliberately: a test that runs rustdoc
// gets the toolchain's own, the documented contract, whoever set it.
// Runner overrides go only when their value carries the shim's argv marker,
// so an operator's own runner survives.
pub const HARNESS_EXEC_UNSET: &[&str] = &[
    HARNESS_SOCKET_ENV,
    HARNESS_STRICT_ENV,
    HARNESS_GATED_ENV,
    RUSTDOC_ENV,
];

// The check pipeline supplies the resolved directory to test and build
// processes. A path with no special empty-value handling.
pub const TEST_BIN_DIR_ENV: &str = "BROKKR_TEST_BIN_DIR";

// A peer launch describes each peer to the outer program: its launcher and
// artifact paths, and how it was built. Several peers number the names from
// `_1`. An absent fact is unknown, so a launch with peers drops the inherited
// names first. Empty features or flags mean there were none.
pub const WITH_EXE_ENV: &str = "BROKKR_WITH_EXE";
pub const WITH_ARTIFACT_ENV: &str = "BROKKR_WITH_ARTIFACT";
pub const WITH_PROFILE_ENV: &str = "BROKKR_WITH_PROFILE";
pub const WITH_COMMIT_ENV: &str = "BROKKR_WITH_COMMIT";
pub const WITH_DIRTY_ENV: &str = "BROKKR_WITH_DIRTY";
pub const WITH_FEATURES_ENV: &str = "BROKKR_WITH_FEATURES";
pub const WITH_FEATURE_FLAGS_ENV: &str = "BROKKR_WITH_FEATURE_FLAGS";
pub const WITH_KEYS: [&str; 7] = [
    WITH_EXE_ENV,
    WITH_ARTIFACT_ENV,
    WITH_PROFILE_ENV,
    WITH_COMMIT_ENV,
    WITH_DIRTY_ENV,
    WITH_FEATURES_ENV,
    WITH_FEATURE_FLAGS_ENV,
];

// Measured calls with a hotpath stage override these in either launch base.
// Unmarked calls treat them like ordinary environment, including empty.
pub const HOTPATH_METRICS_SERVER_OFF_ENV: &str = "HOTPATH_METRICS_SERVER_OFF";
pub const HOTPATH_OUTPUT_FORMAT_ENV: &str = "HOTPATH_OUTPUT_FORMAT";
pub const HOTPATH_OUTPUT_PATH_ENV: &str = "HOTPATH_OUTPUT_PATH";

// Probe-time jobserver values describe the probe's descriptors. Live values,
// including empty, come from the caller. A detached server and its
// supervisor get none, since they outlive the make job the tokens belong to.
// brokkr forwards these values and never validates the descriptors or FIFO
// they name, deliberately: it does not own them, and checking them is the
// jobserver client's job (make, Cargo's jobserver crate), as for any process
// a make recipe runs through an intermediary.
pub const JOBSERVER_KEYS: [&str; 3] = ["MAKEFLAGS", "MFLAGS", "CARGO_MAKEFLAGS"];

// What Git takes its repository, checkout, index, object storage and source of
// attributes from ahead of the directory it runs in. brokkr's own Git commands
// answer for the directory brokkr runs them in, so none inherits these. A Git
// hook or alias that runs brokkr exports some of them. Programs brokkr starts
// for the caller keep them.
// Git's configuration variables are left out on purpose, as are its discovery
// limits, pathspec modes and replacement ref switches (GIT_NO_REPLACE_OBJECTS,
// GIT_REPLACE_REF_BASE). They are the caller's settings, and none makes Git
// answer for another repository. So this is not the list
// `git rev-parse --local-env-vars` prints.
pub const GIT_REPOSITORY_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_GRAFT_FILE",
    "GIT_SHALLOW_FILE",
    "GIT_ATTR_SOURCE",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
];

// Presence in a sweep or profile env map is a config error, even for empty
// values. The first three names select Cargo's isolation inputs. The other
// spawn-stamped keys (cohort, orphan token) are left loadable on purpose:
// refusing them would turn a config that loads today into an error.
pub const RESERVED_SWEEP_ENV: &[&str] = &[
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_TARGET_DIR",
    CAPABILITY_ENV,
    LEASE_MARKER_ENV,
    RUSTC_INFO_CACHE_ENV,
];

// Nextest filters sweep values for every key its child policy can render,
// including when there is no hold or orphan registration to render. The
// lease marker is not in the set on purpose: the lane never renders it, so
// filtering would only change what an existing sweep value reaches.
// Cargo `[env]` with `force` and a package's own `cargo::rustc-env` are
// applied after this rendering and can still replace these values; that is
// the caller's explicit choice, so neither is refused nor restamped.
pub const NEXTEST_POLICY_ENV: &[&str] =
    &[CAPABILITY_ENV, RUSTC_INFO_CACHE_ENV, TEST_RUN_ENV, EXEC_ENV];

const HOLD_BOUND_ENV: [&str; 7] = [
    CAPABILITY_ENV,
    HOLD_HOME_ENV,
    HOLD_CWD_ENV,
    EXEC_ENV,
    TEST_RUN_ENV,
    LEASE_MARKER_ENV,
    MARKER_FIFO_ENV,
];

/// Both the supervisor and the frozen serve record drop hold, stack
/// operation and invocation ownership, including a harness attachment.
pub fn detached_keys() -> impl Iterator<Item = &'static str> {
    HOLD_BOUND_ENV
        .into_iter()
        .chain([STACK_OP_ENV, HARNESS_ARTEFACT_DIR_ENV])
}

/// The peer launcher pins hold, serve, stack operation and harness
/// ownership to the peer's record, including absent and empty values.
pub fn peer_pinned_keys() -> impl Iterator<Item = &'static str> {
    HOLD_BOUND_ENV
        .into_iter()
        .chain([SERVE_ENV, STACK_OP_ENV, HARNESS_ARTEFACT_DIR_ENV])
}
