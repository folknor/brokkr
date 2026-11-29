//! `brokkr-rustc-guard`: the `build.rustc-wrapper` that refuses to compile
//! while brokkr holds the benchmark lock.
//!
//! The stray reap (`src/stray.rs`) kills cargo-family processes after the
//! fact; this is the prevention side. Enrolled user-wide by `brokkr guard
//! --install` as `build.rustc-wrapper` in `$CARGO_HOME/config.toml`. When
//! Cargo selects that setting, it sends both probes and compiles here.
//!
//! The wrapper is uniform on purpose: brokkr's own cargo goes through it too,
//! and the gate is decided at runtime, never by unsetting the wrapper. The
//! wrapper's identity is part of cargo's compile fingerprint (cargo #9348),
//! so a brokkr that bypassed it by env would ping-pong full rebuilds against
//! every other build in the same target dir.
//!
//! Decision, in order:
//! 1. `--brokkr-guard-info` alone - answer the version handshake and exit.
//! 2. The invocation classifies as a compiler-information query - exec, no
//!    lease, no capability asked. Queries compile nothing, and refusing one
//!    poisons cargo's persistent rustc-info cache (see [`classify`]).
//! 3. `BROKKR_CARGO` set and non-empty - exec. The manual escape hatch.
//! 4. Take a shared compile lease, read the published capability hash under
//!    it, then probe the brokkr lock (`$HOME/.brokkr/brokkr.lock`) last:
//!    not held - exec while keeping the lease through the compiler; held -
//!    exec only with a matching `BROKKR_HOLD_NONCE`, refuse (exit 1) otherwise.
//!
//! Fail-open everywhere except a demonstrably held flock: an unset or empty
//! `$HOME`, a missing lock file, or broken lease infrastructure all exec. The
//! guard is a benchmark-hygiene fence, not a security boundary - a wrong
//! refusal breaks someone's build, a wrong pass costs one reap cycle.
//!
//! Self-contained: no clap, no history row, no brokkr crate (the package has
//! no lib target). It reads nothing from `/proc`: process ancestry plays no
//! part in the decision (see the note above [`probe_hold`]).

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[allow(dead_code)] // The standalone guard only reads the compile-admission keys.
#[path = "../child_env.rs"]
mod child_env;

mod lock_probe {
    include!("../lock_probe.rs");
}

#[allow(dead_code)] // The fixture generator uses the encoder, but only the holder decodes full records.
mod lock_record {
    include!("../lock_record.rs");
    include!("../lock_record_codec.rs");
}

#[cfg(test)] // Only the tests hold the classifier's allowlists to rustc's arity.
#[allow(dead_code)] // The walk serves the main crate.
#[path = "../rustc_args.rs"]
mod rustc_args;

#[path = "rustc_guard/decision_probe.rs"]
mod decision_probe;

#[allow(dead_code)] // The guard clears a flag; the launcher's duplication goes unused here.
#[path = "../process/exec_fd.rs"]
mod exec_fd;

use lock_probe::protocol;
use lock_probe::{AuthHash, Nonce};

/// The shared path source keeps the standalone guard and main crate on the same
/// per-user lock-path rule without linking the brokkr crate. The guard reads
/// only the `_at` resolvers; the environment-reading ones serve the main crate.
#[allow(dead_code)]
mod user_dirs {
    include!("../user_dirs/paths.rs");
}

#[allow(clippy::print_stdout, clippy::print_stderr)] // Data or subprocess protocol output; preserve its bytes and stream.
fn main() {
    let mut args = std::env::args_os();
    let _self = args.next();
    let Some(real) = args.next() else {
        eprintln!(
            "brokkr-rustc-guard: no wrapped command given (cargo invokes this as `guard <rustc> <args...>`)"
        );
        std::process::exit(2);
    };
    let rest: Vec<OsString> = args.collect();
    if real == protocol::GUARD_INFO_ARG && report_info(&rest) {
        return;
    }

    let mut cmd = Command::new(&real);
    cmd.args(&rest);

    // Compiler-information queries are admitted unconditionally, before any
    // lease or lock question is asked. Two reasons, both load-bearing:
    //
    // - A query compiles nothing (the classifier only accepts invocation
    //   shapes rustc answers before expansion and codegen), so refusing it
    //   buys no exclusion for a measurement.
    // - Cargo PERSISTS a failed `rustc -vV`/`--print` probe - stderr and all -
    //   in `target/.rustc_info.json`, keyed by a fingerprint that is blind to
    //   inherited env vars. A refusal here therefore poisons the shared probe
    //   cache: every later cargo with the same fingerprint, brokkr's own
    //   correctly-stamped children included, replays the refusal without ever
    //   spawning this guard, and neither the capability nor BROKKR_CARGO can
    //   cure it. Demonstrated live 2026-09-10 against a piners `cargo doc`
    //   script check.
    //
    // No lease is taken and no BROKKR_COMPILE_LEASE marker is set: the
    // invariant is that every invocation CAPABLE of compilation participates,
    // and a query holding a lease would only delay drains. An inherited
    // marker from an admitted ancestor rides along untouched.
    if classify(&rest) == Invocation::Query {
        exec_compiler(cmd);
    }

    let lease = match decide() {
        Decision::Admitted(lease) | Decision::Idle(lease) => Some(lease),
        // Keep the share for the next acquisition. An inconclusive probe has
        // always been silent, including when no holder has created its file.
        Decision::Unverified {
            lease,
            cause: _cause,
        } => Some(lease),
        Decision::Override => None,
        Decision::Unleased(why) => {
            // Fail open, and say so. This execution is outside the exclusion
            // guarantee: brokkr may be measuring alongside it and cannot know.
            eprintln!(
                "brokkr-rustc-guard: {why}; compiling without a lease, outside brokkr's \
                 exclusion guarantee"
            );
            None
        }
        Decision::Refused { lease, why } => {
            drop(lease);
            eprintln!(
                "brokkr-rustc-guard: refusing to compile - {why}. `brokkr lock` shows the \
                 holder; {}=1 overrides.",
                child_env::CARGO_OVERRIDE_ENV
            );
            // A refused invocation carrying a `--print` or version request is
            // one `classify` did not recognize as a query - which means cargo
            // may PERSIST this refusal in its rustc info cache and replay it
            // later, holder or no holder, hatch or no hatch. Say so in the
            // message itself, because the message is exactly what gets
            // replayed: the reader of the cached copy sees no hold and no way
            // this text should apply, and this line is their explanation.
            if rest.iter().any(|a| {
                a.to_str().is_some_and(|s| {
                    s == "--print"
                        || s.starts_with("--print=")
                        || matches!(s, "-vV" | "-V" | "--version")
                })
            }) {
                eprintln!(
                    "brokkr-rustc-guard: note: cargo may cache this refusal in \
                     .rustc_info.json under its target directory and replay it after the \
                     hold ends; if you are reading this with no brokkr running, re-probe with \
                     {}=0 {}=1",
                    child_env::RUSTC_INFO_CACHE_ENV,
                    child_env::CARGO_OVERRIDE_ENV
                );
            }
            std::process::exit(1);
        }
    };

    // Tell any brokkr started from inside this compilation - a proc macro that
    // shells out - to refuse a fresh hold rather than deadlock waiting to drain
    // the very lease its own ancestor is holding.
    if lease.is_some() {
        // The marker also warns a child whose own copy of the fd was closed:
        // its waiting ancestor may still have a copy. The environment and
        // the fd can be scrubbed independently, so this cannot prove ancestry.
        cmd.env(child_env::LEASE_MARKER_ENV, "1");
    }
    // Keep the lease in scope through exec. The compiler inherits the fd on
    // success, and the kernel closes it on exit if exec fails.
    exec_compiler(cmd);
}

// Answer the handshake and fixture request without accessing the live
// lock infrastructure. An old guard treats the flag as the wrapped
// executable and ordinarily reports an exec failure (127).
#[allow(clippy::print_stdout, clippy::print_stderr)] // Guard protocol output.
fn report_info(args: &[OsString]) -> bool {
    match args {
        [] => println!("{}", protocol::guard_handshake()),
        [arg] if arg == OsStr::new(decision_probe::ARG) => {
            if let Err(error) = decision_probe::emit() {
                eprintln!("brokkr-rustc-guard: could not write decision fixtures: {error}");
                std::process::exit(2);
            }
        }
        _ => return false,
    }
    true
}

// Successful exec leaves cargo observing rustc's own exit or signal. A
// failed exec is a wrapper error, with the same status for queries and builds.
#[allow(clippy::print_stderr)] // Wrapper protocol output.
fn exec_compiler(mut cmd: Command) -> ! {
    let err = cmd.exec();
    eprintln!(
        "brokkr-rustc-guard: exec {} failed: {err}",
        cmd.get_program().to_string_lossy()
    );
    std::process::exit(127);
}

// The only variable-length field before auth from the holder is the escaped
// CODEX_THREAD_ID. Allow room for a Linux exec environment entry even on
// hosts with 64 KiB pages. The reader stops at auth in ordinary records.
const MAX_AUTH_PREFIX_BYTES: u64 = 8 * 1024 * 1024;

/// The published capability hash, or `None` for an explicitly empty field.
///
/// Read while holding the shared compile lease, which blocks publication of a
/// new capability. Parse first-occurrence-wins, matching the writer's format.
/// A holder emits identity and `auth` first and keeps them byte-identical
/// across its rewrites after capability publication.
fn read_auth(file: &File, path: &Path) -> Result<Option<AuthHash>, AuthReadError> {
    let mut reader = BufReader::with_capacity(1024, file.take(MAX_AUTH_PREFIX_BYTES));
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line).map_err(|source| {
            AuthReadError::Io(ProtocolIo::at(Operation::ReadAuth, path, source))
        })?;
        if !line.ends_with(b"\n") && reader.get_ref().limit() == 0 {
            let source =
                io::Error::other("the brokkr lock authorization prefix exceeds its read limit");
            return Err(AuthReadError::PrefixLimit(ProtocolIo::at(
                Operation::ReadAuth,
                path,
                source,
            )));
        }
        if line.is_empty() {
            return Err(AuthReadError::MissingField);
        }
        let text = std::str::from_utf8(&line).map_err(|_| AuthReadError::Encoding)?;
        if let Some((key, value)) = text.lines().next().and_then(|line| line.split_once('='))
            && key == lock_record::AUTH
        {
            return if value.is_empty() {
                Ok(None)
            } else {
                AuthHash::parse(value)
                    .map(Some)
                    .ok_or(AuthReadError::InvalidHash)
            };
        }
    }
}

/// The two paths the admission decision reads. Supplying them separately from
/// the environment lets tests exercise the production decision against
/// isolated lock files without mutating process-global variables.
#[derive(Debug)]
struct ProtocolPaths {
    lock_file: PathBuf,
    compile_lock: PathBuf,
}

impl ProtocolPaths {
    fn from_home(home: Option<&Path>) -> Option<Self> {
        Some(Self {
            lock_file: user_dirs::lock_file_at(home)?,
            compile_lock: user_dirs::compile_lock_at(home)?,
        })
    }
}

/// The lease this compilation holds, kept alive across `exec`.
///
/// Closing the file releases the share once the last inherited reference is
/// gone. A detached helper can keep it open past rustc's exit. Binding it to
/// rustc's lifetime would require a separate supervisor that can survive
/// wrapper exec and preserve Cargo's direct exit and signal semantics.
struct Lease {
    _file: std::fs::File,
}

impl Lease {
    /// Take a shared lease on the compile lock and make it survive `exec`.
    fn take(path: &Path) -> Result<Self, ProtocolIo> {
        // Created if absent, and never unlinked or replaced by anyone: the
        // drain's proof is an exclusive flock on this *inode*, so a fresh inode
        // at the same path would split the exclusion in two.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|source| ProtocolIo::at(Operation::OpenLease, path, source))?;
        let fd = file.as_raw_fd();
        // SAFETY: flock on an fd owned by `file`, live for the call.
        if unsafe { libc::flock(fd, libc::LOCK_SH) } != 0 {
            return Err(ProtocolIo::last(Operation::FlockLease, path));
        }
        // Clear CLOEXEC so the exec'd compiler inherits the share. flock
        // records live on the open file description, so the lock rides through
        // exec and is released by the kernel when the last holder of that
        // description exits - crash included, with nothing to clean up.
        //
        // A failure here is not survivable as an admission: we would exec a
        // compiler believing it leased when it did not, which is precisely the
        // overlap the lease exists to prevent. Release and let the caller fail
        // open explicitly instead.
        exec_fd::clear_close_on_exec_with(fd, |step, source| {
            let operation = match step {
                exec_fd::FlagOperation::Read => Operation::GetLeaseFlags,
                exec_fd::FlagOperation::Write => Operation::SetLeaseFlags,
            };
            ProtocolIo::at(operation, path, source)
        })?;
        Ok(Self { _file: file })
    }
}

enum Operation {
    OpenLease,
    FlockLease,
    GetLeaseFlags,
    SetLeaseFlags,
    ReadAuth,
    OpenHold,
    ProbeHold,
}

struct ProtocolIo {
    operation: Operation,
    path: PathBuf,
    source: io::Error,
}

impl ProtocolIo {
    fn at(operation: Operation, path: &Path, source: io::Error) -> Self {
        Self {
            operation,
            path: path.to_owned(),
            source,
        }
    }

    fn last(operation: Operation, path: &Path) -> Self {
        Self::at(operation, path, io::Error::last_os_error())
    }
}

impl fmt::Display for ProtocolIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let action = match self.operation {
            Operation::OpenLease => "open the compile lease",
            Operation::FlockLease => "take the shared compile flock",
            Operation::GetLeaseFlags => "get compile lease descriptor flags",
            Operation::SetLeaseFlags => "clear close-on-exec on the compile lease",
            Operation::ReadAuth => "read the brokkr lock record",
            Operation::OpenHold => "open the brokkr lock",
            Operation::ProbeHold => "probe the brokkr lock with a shared flock",
        };
        write!(
            f,
            "could not {action} ({:?}): {}",
            self.path.as_os_str(),
            self.source
        )
    }
}

enum LeaseFailure {
    NoHome,
    Io(ProtocolIo),
}

impl fmt::Display for LeaseFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome => f.write_str("HOME is unset or empty"),
            Self::Io(error) => fmt::Display::fmt(error, f),
        }
    }
}

enum AuthReadError {
    Io(ProtocolIo),
    Encoding,
    MissingField,
    InvalidHash,
    PrefixLimit(ProtocolIo),
}

impl fmt::Display for AuthReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) | Self::PrefixLimit(error) => fmt::Display::fmt(error, f),
            Self::Encoding => f.write_str("the brokkr lock record is not UTF-8"),
            Self::MissingField => f.write_str("the brokkr lock record has no auth field"),
            Self::InvalidHash => f.write_str("the brokkr lock record has an invalid auth hash"),
        }
    }
}

/// What the wrapped invocation is, decided from its arguments alone.
#[derive(PartialEq, Eq, Debug, Clone, Copy)]
enum Invocation {
    /// A compiler-information query that cannot reach codegen. Admitted
    /// without a capability or a lease - see the comment at the call site.
    Query,
    /// Anything else, including anything this parser does not understand.
    /// Takes the full capability/lease path.
    Compile,
}

/// `--print` requests rustc answers and exits on, before expansion, analysis
/// or codegen. `link-args` and `native-static-libs` are deliberately ABSENT:
/// rustc services those by continuing into compilation and printing at the
/// end, so an invocation carrying them is a compile wearing a query's hat.
/// Unknown print names fail closed into `Compile` for the same reason.
const EARLY_PRINTS: &[&str] = &[
    "file-names",
    "sysroot",
    "target-libdir",
    "host-tuple",
    "crate-name",
    "crate-root-lint-levels",
    "cfg",
    "check-cfg",
    "calling-conventions",
    "target-list",
    "target-cpus",
    "target-features",
    "relocation-models",
    "code-models",
    "tls-models",
    "target-spec-json",
    "all-target-specs-json",
    "split-debuginfo",
    "deployment-target",
    "stack-protector-strategies",
    "supported-crate-types",
];

// The decision probe passes this to a stand-in compiler without querying the
// toolchain. The source-level classifier tests pin the literal rustc spelling.
const VERSION_PROBE_ARGS: &[&str] = &["-vV"];
// The guard as the outer wrapper of a nested chain: Cargo's `-vV` reaches it
// with the inner compiler path ahead of the query.
const NESTED_VERSION_ARGS: &[&str] = &["rustc", "-vV"];

/// Long options (`--opt value` / `--opt=value`) a probe legitimately carries
/// and that cannot, by themselves, request codegen or output.
const VALUE_OPTS: &[&str] = &[
    "--print",
    "--crate-name",
    "--crate-type",
    "--edition",
    "--target",
    "--cfg",
    "--check-cfg",
    "--cap-lints",
    "--error-format",
    "--json",
    "--color",
    "--diagnostic-width",
    "--sysroot",
    "--allow",
    "--warn",
    "--deny",
    "--forbid",
    "--force-warn",
];

/// Short options a probe may carry, value attached or separate. With
/// [`VALUE_OPTS`] this is admission policy, not rustc's grammar: arity is
/// `rustc_args`'s, and a test holds both lists to it. The classifier stays
/// hand-written rather than walking `rustc_args::items`, because that walk
/// accepts every spelling getopts does (`--L=path`), and an admission
/// allowlist that fails closed must not widen with it.
const VALUE_LETTERS: &[char] = &['W', 'A', 'D', 'F', 'C', 'Z', 'L', 'l'];

/// Classify the wrapped rustc invocation by parsing its option grammar.
///
/// The shape recognized as a query is the one cargo actually sends when
/// probing a compiler: version requests (`rustc -vV`), and `--print` batteries
/// such as `rustc - --crate-name ___ --print=file-names --crate-type bin ...
/// --print=cfg -Wwarnings`, possibly with the user's RUSTFLAGS appended
/// (`-Ctarget-cpu`, `--cfg`, `-Z...`), a `--target`, and stdin (`-`) as the
/// sole input. Anything with a real source file, an output request (`-o`,
/// `--out-dir`, `--emit`), an unexpanded `@argfile` (rustc would re-read a
/// mutable file after this decision - a classification race), a non-early
/// print, or any option this parser does not know is `Compile`. The failure
/// direction is deliberate: misreading a query as a compile costs one
/// refusal-and-repoke, misreading a compile as a query would let real work
/// run outside the exclusion guarantee.
///
/// A nested wrapper chain is read through one leading operand. With both
/// `rustc-wrapper` (this guard) and `rustc-workspace-wrapper` set, Cargo runs
/// `guard W rustc ARGS`, so `rest` opens with the compiler path. When the
/// whole argv is not a query and its first word is a plain operand (UTF-8,
/// not `-`, not an option), the remainder is classified alone. Cargo never
/// opens a direct rustc argv with a bare operand, and either way the tail
/// must itself be a query shape stock rustc answers before expansion: a
/// stripped source file before `-vV` or an early print is still answered
/// early. The guard learns the chain from argv only, since a wrapper set in
/// a Cargo config file reaches it through nothing else, so this trusts a
/// nested wrapper to forward a query as it trusts the direct one to.
///
/// rustc expands a raw `@file` token before parsing options, including one
/// in an option's value position, so any token opening with `@` is a
/// compile before anything else is read.
fn classify(args: &[std::ffi::OsString]) -> Invocation {
    if args
        .iter()
        .any(|a| a.as_encoded_bytes().first() == Some(&b'@'))
    {
        return Invocation::Compile;
    }
    if classify_direct(args) == Invocation::Query {
        return Invocation::Query;
    }
    match args.split_first() {
        Some((first, tail))
            if first
                .to_str()
                .is_some_and(|word| !word.is_empty() && !word.starts_with('-')) =>
        {
            classify_direct(tail)
        }
        _ => Invocation::Compile,
    }
}

/// [`classify`] for an argv that opens with rustc's own arguments.
fn classify_direct(args: &[std::ffi::OsString]) -> Invocation {
    let mut strs = Vec::with_capacity(args.len());
    for a in args {
        match a.to_str() {
            Some(s) => strs.push(s),
            None => return Invocation::Compile,
        }
    }

    // Version-only requests: every arg is a version/verbosity flag and at
    // least one actually requests the version.
    let version_flag = |s: &str| matches!(s, "-vV" | "-V" | "--version");
    if strs.iter().any(|s| version_flag(s))
        && strs
            .iter()
            .all(|s| version_flag(s) || matches!(*s, "-v" | "--verbose"))
    {
        return Invocation::Query;
    }

    let mut prints: Vec<String> = Vec::new();
    let mut positionals = 0usize;
    let mut stdin_input = false;
    let mut i = 0;
    while i < strs.len() {
        let arg = strs[i];
        i += 1;
        if arg == "-" {
            stdin_input = true;
            positionals += 1;
            continue;
        }
        if arg == "--" {
            // Everything after is positional input; a query has none beyond
            // the one stdin marker handled above.
            positionals += strs.len() - i;
            i = strs.len();
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let dashed = format!("--{name}");
            if !VALUE_OPTS.contains(&dashed.as_str()) {
                return Invocation::Compile;
            }
            let value = match attached {
                Some(v) => v.to_owned(),
                None => {
                    let Some(next) = strs.get(i) else {
                        return Invocation::Compile;
                    };
                    i += 1;
                    (*next).to_owned()
                }
            };
            if name == "print" {
                prints.push(value);
            }
            continue;
        }
        if let Some(short) = arg.strip_prefix('-') {
            // Lint, codegen, unstable and search-path flags: value attached
            // (`-Wwarnings`, `-Ctarget-cpu=native`) or separate (`-W warnings`).
            // A probe inherits these from RUSTFLAGS; none of them turns a
            // print request into a compile, because the early print exits
            // first. Any other short flag is unknown here and fails closed.
            let mut chars = short.chars();
            let letter = chars.next();
            if letter.is_some_and(|l| VALUE_LETTERS.contains(&l)) {
                if chars.next().is_none() {
                    // Separated form consumes the next arg as its value.
                    if strs.get(i).is_none() {
                        return Invocation::Compile;
                    }
                    i += 1;
                }
                continue;
            }
            return Invocation::Compile;
        }
        if arg.starts_with('@') {
            return Invocation::Compile;
        }
        positionals += 1;
    }

    let inputs_ok = positionals == 0 || (positionals == 1 && stdin_input);
    if inputs_ok && !prints.is_empty() && prints.iter().all(|p| EARLY_PRINTS.contains(&p.as_str()))
    {
        return Invocation::Query;
    }
    Invocation::Compile
}

/// Why this rustc was admitted or refused. Carried so the refusal can name the
/// rule rather than making the next reader reconstruct it - the absence of that
/// is what made the last failure of this fence expensive to diagnose.
enum Decision {
    /// The human escape hatch. Outside the exclusion guarantee by design.
    Override,
    /// Leased, with a matching published capability and a held flock.
    Admitted(Lease),
    /// No hold is active; carry the lease into the compiler so a hold that
    /// starts after this decision drains this compilation before protected work.
    ///
    /// Without it, a compiler that probed "not held" an instant before a hold
    /// took the flock ran unleased through the drain, and the post-hold stray
    /// scan misses it too when the exec lands after that scan - an unseen
    /// compile beside a measurement. The cost is that every idle compile (an
    /// IDE check) in flight at hold start now blocks the drain; the holder
    /// bounds that by reaping strays after a short first window
    /// (`DRAIN_REAP_AFTER` in `src/lock/hold_protocol.rs`), and those compilers were
    /// going to be reaped after the drain regardless.
    Idle(Lease),
    /// The lease is live but the hold probe could not establish liveness.
    Unverified { lease: Lease, cause: ProtocolIo },
    /// The lease could not be established at all. Fails open, and this
    /// execution is outside the exclusion guarantee.
    Unleased(LeaseFailure),
    /// A hold is active and this process does not carry its capability.
    Refused { lease: Lease, why: Refusal },
}

enum Refusal {
    Starting,
    Auth(AuthReadError),
    NoCapability,
    InvalidCapability,
    OtherHold,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Starting => {
                f.write_str("a brokkr hold is starting up and is not admitting compilers yet")
            }
            Self::Auth(error) => write!(f, "a brokkr hold is active but {error}"),
            Self::NoCapability => f.write_str("this process carries no brokkr capability"),
            Self::InvalidCapability => {
                f.write_str("this process carries an invalid brokkr capability")
            }
            Self::OtherHold => {
                f.write_str("this process carries a capability for a different hold")
            }
        }
    }
}

fn decide() -> Decision {
    let home = protocol_home(
        std::env::var_os(protocol::HOME_ENV),
        |key| std::env::var_os(key),
        another_directory,
    );
    let paths = ProtocolPaths::from_home(home.as_deref());
    decide_with(paths.as_ref(), |key| std::env::var_os(key))
}

/// The home whose lock this compile leases. A relative `HOME` resolves
/// against the cwd, and rustc runs in the package directory, so a holder's
/// relative `HOME` would name another directory here. The holder stamps its
/// spelling and absolute cwd beside its nonce (`crate::hold` in the main
/// crate); when this process carries a well-formed nonce, the same relative
/// spelling, and a cwd that is another directory, the home is anchored at the
/// holder's cwd. A different `HOME` is a deliberate choice of another lock
/// and is left alone. So is the holder's own directory, compared by identity
/// rather than spelling so a renamed cwd keeps the lookup that reaches the
/// held lock, and so is any case where either directory cannot be examined.
/// The lease and hash checks that follow are unchanged: the hint only
/// chooses which lock they run against.
fn protocol_home<F, D>(home: Option<OsString>, mut env: F, elsewhere: D) -> Option<PathBuf>
where
    F: FnMut(&str) -> Option<OsString>,
    D: FnOnce(&Path) -> bool,
{
    let home = home.filter(|home| !home.is_empty()).map(PathBuf::from)?;
    if home.is_absolute() {
        return Some(home);
    }
    let well_formed = env(child_env::CAPABILITY_ENV)
        .and_then(|nonce| nonce.into_string().ok())
        .and_then(|nonce| Nonce::parse(&nonce))
        .is_some();
    let same_spelling = env(child_env::HOLD_HOME_ENV).is_some_and(|held| held == home.as_os_str());
    let holder_cwd = env(child_env::HOLD_CWD_ENV)
        .map(PathBuf::from)
        .filter(|cwd| cwd.is_absolute());
    match holder_cwd {
        Some(holder_cwd) if well_formed && same_spelling && elsewhere(&holder_cwd) => {
            Some(holder_cwd.join(home))
        }
        _ => Some(home),
    }
}

/// Whether `holder_cwd` is an existing directory other than this process's
/// cwd, by device and inode. Unknown on either side is not elsewhere.
fn another_directory(holder_cwd: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata("."), std::fs::metadata(holder_cwd)) {
        (Ok(here), Ok(there)) => {
            there.is_dir() && (here.dev(), here.ino()) != (there.dev(), there.ino())
        }
        _ => false,
    }
}

/// The guard's admission decision, with filesystem locations and environment
/// lookup supplied by the caller. Production passes the current user's lock
/// paths and `var_os`; tests pass scratch paths and a fixed lookup table.
fn decide_with<F>(paths: Option<&ProtocolPaths>, mut env: F) -> Decision
where
    F: FnMut(&str) -> Option<OsString>,
{
    // First, and before any lease: a hatch that needs working lock
    // infrastructure is useless exactly when it is needed.
    if env(child_env::CARGO_OVERRIDE_ENV).is_some_and(|v| !v.is_empty()) {
        return Decision::Override;
    }

    // Lease first, then check. Taking the share before reading the capability
    // is what makes the read meaningful: a new hold cannot republish the
    // capability without the exclusive lock this share excludes, so the value
    // we read precedes any new protected work. A handoff can still replace
    // the record with a draining marker. Reading first and locking second
    // would allow a handoff to finish before we take the share.
    // The holder owns creation of the state directory. Creating it here
    // could turn a formerly unleased fail-open into a refusal or a wait if
    // another hold acquires the newly reachable files first.
    let Some(paths) = paths else {
        return Decision::Unleased(LeaseFailure::NoHome);
    };
    let lease = match Lease::take(&paths.compile_lock) {
        Ok(lease) => lease,
        Err(error) => return Decision::Unleased(LeaseFailure::Io(error)),
    };

    let file = match open_hold(&paths.lock_file) {
        Ok(file) => file,
        Err(cause) => return Decision::Unverified { lease, cause },
    };
    let published = read_auth(&file, &paths.lock_file);

    // The flock is the sole authority on whether a hold exists, and it is
    // consulted *last* so it has the final word - the window between reading the
    // record and probing is as small as it can be.
    //
    // Asking about the record first and the flock only as a fallback is a bug
    // this cost a probe to find: abnormal termination leaves the metadata behind
    // while the kernel releases the flock, so a crashed brokkr publishes a
    // perfectly well-formed capability that matches nobody. Deciding on the
    // record alone refused every compile on the machine until something
    // rewrote the file. A leftover record is inert; only a live flock is a hold.
    match probe_hold(&file, &paths.lock_file) {
        Ok(false) => return Decision::Idle(lease),
        Err(cause) => return Decision::Unverified { lease, cause },
        Ok(true) => {}
    }

    // A hold is active. An empty `auth` means it is still draining and admitting
    // nobody; a non-empty one must match the capability we carry.
    let published = match published {
        Ok(Some(published)) => published,
        Ok(None) => {
            return Decision::Refused {
                lease,
                why: Refusal::Starting,
            };
        }
        Err(AuthReadError::PrefixLimit(cause)) => {
            // A read cut short by our own limit cannot establish whether a
            // capability matches. Keep the lease and fail open silently.
            return Decision::Unverified { lease, cause };
        }
        Err(error) => {
            return Decision::Refused {
                lease,
                why: Refusal::Auth(error),
            };
        }
    };
    let inherited = env(child_env::CAPABILITY_ENV).filter(|nonce| !nonce.is_empty());
    let why = match inherited.as_deref() {
        None => Refusal::NoCapability,
        Some(nonce) => match nonce.to_str().and_then(Nonce::parse) {
            Some(nonce) if nonce.auth_hash() == published => return Decision::Admitted(lease),
            Some(_) => Refusal::OtherHold,
            None => Refusal::InvalidCapability,
        },
    };
    Decision::Refused { lease, why }
}

fn open_hold(path: &Path) -> Result<File, ProtocolIo> {
    let open_error = |source| ProtocolIo::at(Operation::OpenHold, path, source);
    // A FIFO can block in open itself. Check the type on the opened
    // descriptor and use that same descriptor for the auth read and flock.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(open_error)?;
    if !file.metadata().map_err(open_error)?.is_file() {
        return Err(open_error(io::Error::other("expected a regular lock file")));
    }
    Ok(file)
}

// The `/proc` ancestry walk that used to admit "anything under a process named
// brokkr" lived here. It is gone rather than kept as a fallback, for two
// reasons. It is spoofable - a shell copied to a file named `brokkr` admitted
// every compiler beneath it - and it is an inference about process shape, so it
// fails wherever shape is not visible: a PID namespace, a restricted `/proc`, a
// child that reparents. Its failure direction was the worst available, refusing
// the one process that must be allowed, because for brokkr's own builds the lock
// is always held. The inherited capability answers the same question without
// asking the kernel to describe the process tree.

/// Probe for the exclusive brokkr hold with a non-blocking *shared* flock on
/// `$HOME/.brokkr/brokkr.lock`. Shared, so concurrent guard probes never
/// conflict with each other, only with brokkr's exclusive hold; non-blocking,
/// so the probe conflicts rather than queues. The fd drops (and any
/// momentary shared hold releases) before the caller execs. A syscall
/// failure leaves the hold unverified.
fn probe_hold(file: &File, path: &Path) -> Result<bool, ProtocolIo> {
    // The same shared probe as `lockfile::status`: a status query can hold a
    // compatible shared lock but can never make this guard mistake an idle
    // interval for a live brokkr hold.
    lock_probe::try_shared(file.as_raw_fd())
        .map(|acquired| !acquired)
        .map_err(|source| ProtocolIo::at(Operation::ProbeHold, path, source))
}

#[cfg(test)]
mod classify_tests {
    use super::{Invocation, classify};

    fn args(list: &[&str]) -> Vec<std::ffi::OsString> {
        list.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn allowlisted_value_options_take_values_in_rustcs_grammar() {
        for long in super::VALUE_OPTS {
            let name = long.trim_start_matches("--");
            assert!(super::rustc_args::LONG_VALUES.contains(&name), "{long}");
        }
        for letter in super::VALUE_LETTERS {
            assert!(super::rustc_args::SHORT_VALUES.contains(letter), "{letter}");
        }
    }

    #[test]
    fn a_one_letter_long_alias_stays_gated() {
        // getopts reads `--L=path` as `-L path`; the guard admits only the
        // spellings it lists, so this print stays a compile.
        assert_eq!(
            classify(&args(&["-", "--print=cfg", "--L=path"])),
            Invocation::Compile
        );
    }

    #[test]
    fn version_probe_is_a_query() {
        assert_eq!(classify(&args(&["-vV"])), Invocation::Query);
        assert_eq!(
            classify(&args(&["--version", "--verbose"])),
            Invocation::Query
        );
        // Verbosity alone requests nothing.
        assert_eq!(classify(&args(&["-v"])), Invocation::Compile);
    }

    #[test]
    fn cargos_target_probe_is_a_query() {
        // The observed shape, RUSTFLAGS included, that poisoned the cache
        // when refused.
        assert_eq!(
            classify(&args(&[
                "-",
                "--crate-name",
                "___",
                "--print=file-names",
                "--crate-type",
                "bin",
                "--crate-type",
                "rlib",
                "--crate-type",
                "proc-macro",
                "--print=sysroot",
                "--print=split-debuginfo",
                "--print=crate-name",
                "--print=cfg",
                "-Wwarnings",
                "-Zthreads=8",
                "-Ctarget-cpu=native",
                "-Clink-arg=-fuse-ld=wild",
                "--cfg=some_flag",
            ])),
            Invocation::Query
        );
        assert_eq!(
            classify(&args(&[
                "--print=target-spec-json",
                "-Zunstable-options",
                "--target",
                "x86_64-unknown-linux-gnu"
            ])),
            Invocation::Query
        );
    }

    #[test]
    fn compilation_continuing_prints_stay_gated() {
        // rustc services these by compiling first; they are not queries.
        assert_eq!(
            classify(&args(&["main.rs", "--print=link-args"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&[
                "-",
                "--crate-type=staticlib",
                "--print=native-static-libs"
            ])),
            Invocation::Compile
        );
        // Unknown print names fail closed.
        assert_eq!(
            classify(&args(&["--print=whatever-new-mode"])),
            Invocation::Compile
        );
    }

    #[test]
    fn real_compiles_are_never_queries() {
        assert_eq!(
            classify(&args(&[
                "--crate-name",
                "foo",
                "src/lib.rs",
                "--emit=dep-info,metadata"
            ])),
            Invocation::Compile
        );
        // A source file after an early print is still an input. Leading the
        // argv it reads as a nested compiler operand, and rustc answers the
        // query tail before reading it either way.
        assert_eq!(
            classify(&args(&["--print=cfg", "src/lib.rs"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["src/lib.rs", "--print=cfg", "src/main.rs"])),
            Invocation::Compile
        );
        // Output requests, argfiles and unknown options fail closed.
        assert_eq!(
            classify(&args(&["--print=cfg", "--out-dir", "x"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["@args.txt", "--print=cfg"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["--print=cfg", "--mystery-flag"])),
            Invocation::Compile
        );
        // Positionals after `--` are inputs.
        assert_eq!(
            classify(&args(&["--print=cfg", "--", "lib.rs"])),
            Invocation::Compile
        );
        // No print request at all: nothing was asked, assume the worst.
        assert_eq!(
            classify(&args(&["--crate-name", "foo"])),
            Invocation::Compile
        );
    }

    #[test]
    fn a_nested_chain_query_is_read_past_the_compiler_operand() {
        // `guard W rustc -vV`: the guard execs W with the rest.
        assert_eq!(classify(&args(&["rustc", "-vV"])), Invocation::Query);
        assert_eq!(
            classify(&args(&[
                "/opt/rust/bin/rustc",
                "-",
                "--crate-name",
                "___",
                "--print=cfg"
            ])),
            Invocation::Query
        );
        // Only one operand is read past, and the tail must be a query.
        assert_eq!(
            classify(&args(&["w2", "rustc", "-vV"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["rustc", "--crate-name", "foo", "src/lib.rs"])),
            Invocation::Compile
        );
        assert_eq!(classify(&args(&["rustc"])), Invocation::Compile);
    }

    #[test]
    fn a_response_file_anywhere_is_a_compile() {
        // rustc expands a raw `@` token before parsing, value slots included.
        assert_eq!(
            classify(&args(&["--print", "@cfg.txt"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["-", "--cfg", "@more", "--print=cfg"])),
            Invocation::Compile
        );
        assert_eq!(
            classify(&args(&["rustc", "@args.txt"])),
            Invocation::Compile
        );
    }

    #[test]
    fn dangling_value_options_fail_closed() {
        assert_eq!(classify(&args(&["--print"])), Invocation::Compile);
        assert_eq!(classify(&args(&["--print=cfg", "-W"])), Invocation::Compile);
        // Non-UTF-8 anywhere is not parsed, so not admitted.
        use std::os::unix::ffi::OsStringExt;
        let bad = std::ffi::OsString::from_vec(vec![0x2d, 0xff, 0xfe]);
        assert_eq!(classify(&[bad]), Invocation::Compile);
    }
}

#[cfg(test)]
mod decision_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs::{self, File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        Decision, Nonce, ProtocolPaths, Refusal, child_env, decide_with, lock_record, protocol,
    };

    static NEXT_SCRATCH: AtomicU64 = AtomicU64::new(0);
    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_NONCE: &str = "fedcba9876543210fedcba9876543210";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let serial = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
            // Inside the checkout's gitignored `target/`, never the system
            // temporary directory.
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join("rustc-guard-test-scratch")
                .join(format!("{}-{serial}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn paths(&self, auth: Option<&str>) -> ProtocolPaths {
            let lock_file = self.0.join(protocol::LOCK_FILE);
            let record = lock_record::Record {
                auth: auth.unwrap_or_default().to_owned(),
                draining: auth.is_none(),
                ..lock_record::Record::default()
            };
            fs::write(&lock_file, record.encode()).unwrap();

            let compile_lock = self.0.join(protocol::COMPILE_LOCK_FILE);
            File::create(&compile_lock).unwrap();
            ProtocolPaths {
                lock_file,
                compile_lock,
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    fn vars(entries: &[(&str, &str)]) -> HashMap<String, OsString> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(*value)))
            .collect()
    }

    #[test]
    fn a_holder_relative_home_is_anchored_at_its_cwd_only_for_the_same_spelling() {
        let pair = |home: &str, cwd: &str, nonce: &str| {
            vars(&[
                (child_env::CAPABILITY_ENV, nonce),
                (child_env::HOLD_HOME_ENV, home),
                (child_env::HOLD_CWD_ENV, cwd),
            ])
        };
        // `cwd` stands for this process's directory; a holder cwd is
        // elsewhere when it names another one.
        let resolve = |home: Option<&str>, cwd: &str, variables: &HashMap<String, OsString>| {
            super::protocol_home(
                home.map(OsString::from),
                |name| variables.get(name).cloned(),
                |holder: &Path| holder != Path::new(cwd),
            )
        };
        let hint = pair("state", "/work", NONCE);
        assert_eq!(
            resolve(Some("state"), "/work/pkg", &hint),
            Some(PathBuf::from("/work/state"))
        );
        // The same cwd already agrees; another spelling chose another lock.
        assert_eq!(
            resolve(Some("state"), "/work", &hint),
            Some(PathBuf::from("state"))
        );
        assert_eq!(
            resolve(Some("other"), "/work/pkg", &hint),
            Some(PathBuf::from("other"))
        );
        assert_eq!(
            resolve(Some("/home/u"), "/work/pkg", &hint),
            Some(PathBuf::from("/home/u"))
        );
        assert_eq!(resolve(None, "/work/pkg", &hint), None);
        // No usable hint: an empty pair, a relative holder cwd, a malformed nonce.
        for variables in [
            pair("", "", NONCE),
            pair("state", "work", NONCE),
            pair("state", "/work", "short"),
            vars(&[]),
        ] {
            assert_eq!(
                resolve(Some("state"), "/work/pkg", &variables),
                Some(PathBuf::from("state"))
            );
        }
    }

    fn decide_with_vars(paths: &ProtocolPaths, variables: &HashMap<String, OsString>) -> Decision {
        decide_with(Some(paths), |name| variables.get(name).cloned())
    }

    fn hold_exclusive(path: &Path) -> File {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        // SAFETY: `file` owns this descriptor and remains alive while the test
        // asks the guard to probe the same lock through a separate descriptor.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) }, 0);
        file
    }

    #[test]
    fn override_is_checked_before_lock_infrastructure() {
        let variables = vars(&[(child_env::CARGO_OVERRIDE_ENV, "1")]);
        assert!(matches!(
            decide_with(None, |name| variables.get(name).cloned()),
            Decision::Override
        ));
    }

    #[test]
    fn missing_compile_lease_fails_open() {
        let scratch = Scratch::new();
        let paths = ProtocolPaths {
            lock_file: scratch.0.join(protocol::LOCK_FILE),
            compile_lock: scratch.0.join("missing").join(protocol::COMPILE_LOCK_FILE),
        };
        let variables = HashMap::new();
        assert!(matches!(
            decide_with_vars(&paths, &variables),
            Decision::Unleased(_)
        ));
    }

    #[test]
    fn an_unheld_lock_admits_with_a_lease() {
        let scratch = Scratch::new();
        let paths = scratch.paths(None);
        let variables = HashMap::new();
        match decide_with_vars(&paths, &variables) {
            Decision::Idle(lease) => drop(lease),
            _ => panic!("an idle lock should admit the compiler with a lease"),
        }
    }

    #[test]
    fn an_active_hold_without_a_published_hash_refuses() {
        let scratch = Scratch::new();
        let paths = scratch.paths(None);
        let lock = hold_exclusive(&paths.lock_file);
        let variables = HashMap::new();
        match decide_with_vars(&paths, &variables) {
            Decision::Refused {
                lease,
                why: Refusal::Starting,
            } => drop(lease),
            _ => panic!("an active hold without a hash should refuse"),
        }
        drop(lock);
    }

    #[test]
    fn a_matching_capability_is_admitted_and_a_different_one_is_refused() {
        let auth = Nonce::parse(NONCE).unwrap().auth_hash();
        let scratch = Scratch::new();
        let paths = scratch.paths(Some(auth.as_str()));
        let lock = hold_exclusive(&paths.lock_file);

        let matching = vars(&[(child_env::CAPABILITY_ENV, NONCE)]);
        match decide_with_vars(&paths, &matching) {
            Decision::Admitted(lease) => drop(lease),
            _ => panic!("the published capability should admit its compiler"),
        }

        let different = vars(&[(child_env::CAPABILITY_ENV, OTHER_NONCE)]);
        match decide_with_vars(&paths, &different) {
            Decision::Refused {
                lease,
                why: Refusal::OtherHold,
            } => drop(lease),
            _ => panic!("a different capability should be refused"),
        }
        drop(lock);
    }

    #[test]
    fn empty_manual_override_does_not_bypass_a_live_hold() {
        let scratch = Scratch::new();
        let paths = scratch.paths(None);
        let lock = hold_exclusive(&paths.lock_file);
        let variables = vars(&[(child_env::CARGO_OVERRIDE_ENV, "")]);
        match decide_with_vars(&paths, &variables) {
            Decision::Refused { lease, .. } => drop(lease),
            _ => panic!("an empty override must not bypass a live hold"),
        }
        drop(lock);
    }
}
