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
//! 2. Admit a compiler-information query without a lease or capability.
//!    A capability lets it reuse an answer. Refusing a query
//!    poisons cargo's persistent rustc-info cache (see [`classify`]).
//! 3. `BROKKR_SCRIPT_CHECK` or `BROKKR_LOCK_RUN` set and non-empty - refuse
//!    (exit 1). Neither a script check nor the command of a `brokkr lock run`
//!    may compile, whoever holds the lock.
//! 4. `BROKKR_CARGO` set and non-empty - exec. The manual escape hatch.
//! 5. Take a shared compile lease, read the published capability hash under
//!    it, then probe the brokkr lock (`$HOME/.brokkr/brokkr.lock`) last:
//!    not held - exec while keeping the lease through the compiler; held -
//!    exec only with a matching `BROKKR_HOLD_NONCE`, refuse (exit 1) otherwise.
//!
//! Beyond those two, fail-open everywhere except a demonstrably held
//! flock. An unset, empty or
//! relative `$HOME` leaves the guard without lock paths. A missing lock file
//! or broken lease infrastructure also lets the compiler run. The
//! guard is a benchmark-hygiene fence, not a security boundary - a wrong
//! refusal breaks someone's build, a wrong pass costs one reap cycle.
//!
//! Self-contained: no clap, no history row, no brokkr modules. It takes
//! `brokkr_lock` (including the check's compiler answer protocol),
//! the std-only `brokkr_child_env` and `brokkr_paths` (diagnostics render
//! paths without a project anchor), the libc-only `brokkr_exec_fd`, and
//! `serde_json` for the decision-probe fixtures. It reads nothing from `/proc`: process ancestry plays no
//! part in the decision (see the note above [`probe_hold`]).

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

mod decision_probe;

use brokkr_child_env as child_env;
// The lock protocol crate keeps the guard and the holder on the same wire
// literals, tokens, auth line, HOME rules and lock layout.
use brokkr_lock::{AuthHash, LockLayout, Nonce, PrivateDir};
use brokkr_lock::{auth, protocol};

// Narrower than admission. These are Cargo's host probes. In particular
// no wrapper operand, target JSON, response file, external backend or
// option that can write a file participates.
fn reusable(words: &[OsString], null_input: impl FnOnce() -> bool) -> bool {
    const START: &[&str] = &["-", "--crate-name", "___", "--print=file-names"];
    const END: &[&str] = &[
        "--crate-type",
        "bin",
        "--crate-type",
        "rlib",
        "--crate-type",
        "dylib",
        "--crate-type",
        "cdylib",
        "--crate-type",
        "staticlib",
        "--crate-type",
        "proc-macro",
        "--print=sysroot",
        "--print=split-debuginfo",
        "--print=crate-name",
        "--print=cfg",
        "-Wwarnings",
    ];
    if words == VERSION_PROBE_ARGS {
        return true;
    }
    let Some(words) = words.iter().map(|s| s.to_str()).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let Some(flags) = words
        .strip_prefix(START)
        .and_then(|tail| tail.strip_suffix(END))
    else {
        return false;
    };
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        if *flag == "--cfg" {
            if flags.next().is_none_or(|value| value.starts_with('@')) {
                return false;
            }
        } else if !["-Ctarget-cpu=", "-Clink-arg=", "-Zthreads=", "--cfg="]
            .iter()
            .any(|prefix| flag.starts_with(prefix))
        {
            return false;
        }
    }
    null_input()
}

fn null_stdin() -> bool {
    // Cargo supplies EOF. A caller piping source to '-' must still run.
    use std::os::fd::AsFd as _;
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .and_then(|fd| File::from(fd).metadata())
        .is_ok_and(|m| m.file_type().is_char_device() && m.rdev() == libc::makedev(1, 3))
}

fn main() {
    let mut args = std::env::args_os();
    let _self = args.next();
    let Some(real) = args.next() else {
        diagnostic(format_args!(
            "no wrapped command given (cargo invokes this as `guard <rustc> <args...>`)"
        ));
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
        if reusable(&rest, null_stdin)
            && let Some(result) =
                brokkr_lock::queries::probe(&mut cmd, || Some((PathBuf::from(&real), None)))
        {
            match result {
                Ok(output) => {
                    io::stderr().write_all(&output.stderr).ok();
                    if io::stdout().write_all(&output.stdout).is_err() {
                        std::process::exit(1);
                    }
                    std::process::exit(output.status.code().unwrap_or(1));
                }
                Err(error) => exec_error(&cmd, &error),
            }
        }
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
        Decision::ScriptCheck => {
            diagnostic(format_args!(
                "refusing to compile - a brokkr script check may not run cargo or rustc. \
                 `brokkr man conventions script_check-commands` says what runs it instead"
            ));
            std::process::exit(1);
        }
        Decision::LockRun => {
            diagnostic(format_args!(
                "refusing to compile - cargo may not run beneath `brokkr lock run`. Use brokkr's \
                 own commands (`brokkr man lock-run`). If none of them can do what you \
                 need, stop and tell the user"
            ));
            std::process::exit(1);
        }
        Decision::Unleased(why) => {
            // Fail open, and say so. This execution is outside the exclusion
            // guarantee: brokkr may be measuring alongside it and cannot know.
            diagnostic(format_args!(
                "{why}; compiling without a lease, outside brokkr's \
                 exclusion guarantee"
            ));
            None
        }
        Decision::Refused { lease, why } => {
            drop(lease);
            diagnostic(format_args!(
                "refusing to compile - {why}. `brokkr lock` shows the \
                 holder; {}=1 overrides.",
                child_env::CARGO_OVERRIDE_ENV
            ));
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
                diagnostic(format_args!(
                    "note: cargo may cache this refusal in \
                     .rustc_info.json under its target directory and replay it after the \
                     hold ends; if you are reading this with no brokkr running, re-probe with \
                     {}=0 {}=1",
                    child_env::RUSTC_INFO_CACHE_ENV,
                    child_env::CARGO_OVERRIDE_ENV
                ));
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
fn report_info(args: &[OsString]) -> bool {
    let mut out = io::stdout().lock();
    let written = match args {
        [] => writeln!(out, "{}", protocol::guard_handshake()),
        [arg] if arg == OsStr::new(decision_probe::ARG) => decision_probe::emit(&mut out),
        _ => return false,
    };
    if let Err(error) = written.and_then(|()| out.flush()) {
        diagnostic(format_args!("could not write the guard protocol: {error}"));
        std::process::exit(2);
    }
    true
}

/// Keep diagnostics on stderr and preserve the wrapper's chosen outcome
/// when Cargo has already closed its reader.
fn diagnostic(message: fmt::Arguments<'_>) {
    writeln!(io::stderr().lock(), "brokkr-rustc-guard: {message}").ok();
}

// Successful exec leaves cargo observing rustc's own exit or signal. A
// failed exec is a wrapper error, with the same status for queries and builds.
fn exec_compiler(mut cmd: Command) -> ! {
    let err = cmd.exec();
    exec_error(&cmd, &err)
}

fn exec_error(cmd: &Command, err: &io::Error) -> ! {
    diagnostic(format_args!(
        "exec {} failed: {err}",
        brokkr_paths::path(Path::new(cmd.get_program()))
    ));
    std::process::exit(127);
}

/// The published capability hash, or `None` for an explicitly empty field.
///
/// Read while holding the shared compile lease, which blocks publication of a
/// new capability. The holder writes this line to the flock inode and keeps
/// it unchanged throughout the live hold; `brokkr_lock::auth` owns the format.
fn read_auth(file: &File, path: &Path) -> Result<Option<AuthHash>, AuthReadError> {
    auth::read(file).map_err(|error| match error {
        auth::ReadError::Io(source) => {
            AuthReadError::Io(ProtocolIo::at(Operation::ReadAuth, path, source))
        }
        auth::ReadError::PrefixLimit => AuthReadError::PrefixLimit(ProtocolIo::at(
            Operation::ReadAuth,
            path,
            io::Error::other("the brokkr lock authorization prefix exceeds its read limit"),
        )),
        auth::ReadError::Encoding => AuthReadError::Encoding,
        auth::ReadError::MissingField => AuthReadError::MissingField,
        auth::ReadError::InvalidHash => AuthReadError::InvalidHash,
    })
}

/// The two paths the admission decision reads. Supplying them separately from
/// the environment lets tests exercise the production decision against
/// isolated lock files without mutating process-global variables.
#[derive(Clone, Debug)]
struct ProtocolPaths {
    lock_file: PathBuf,
    compile_lock: PathBuf,
}

impl ProtocolPaths {
    fn from_home(home: Option<&Path>) -> Option<Self> {
        let layout = LockLayout::home(home?);
        Some(Self {
            lock_file: layout.lock_path().to_owned(),
            compile_lock: layout.compile_path(),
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
    fn take(path: &Path, layout: &LockLayout, directory: &PrivateDir) -> Result<Self, ProtocolIo> {
        // Created if absent, and never unlinked or replaced by anyone: the
        // drain's proof is an exclusive flock on this *inode*, so a fresh inode
        // at the same path would split the exclusion in two.
        let file = layout
            .compile(directory)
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
        brokkr_exec_fd::clear_close_on_exec_with(fd, |step, source| {
            let operation = match step {
                brokkr_exec_fd::FlagOperation::Read => Operation::GetLeaseFlags,
                brokkr_exec_fd::FlagOperation::Write => Operation::SetLeaseFlags,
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
    InvalidHome(&'static str),
    Io(ProtocolIo),
}

impl fmt::Display for LeaseFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome => f.write_str("HOME is unset or empty"),
            Self::InvalidHome(error) => f.write_str(error),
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
    "--remap-path-prefix",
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

/// Exact operand-free rustflags accepted on a probe.
const PROBE_FLAGS: &[&str] = &["-O", "-g"];

/// Short options a probe may carry, value attached or separate. With
/// [`VALUE_OPTS`] this is admission policy, not rustc's grammar: arity is
/// `brokkr_rustc_args`'s, and a test holds both lists to it. The classifier
/// stays hand-written rather than walking `brokkr_rustc_args::items`, because that walk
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
        if PROBE_FLAGS.contains(&arg) {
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
    /// Beneath a script check. Refused before the hatch, which a shell can
    /// have exported for good, and before any lease: a read-only script check
    /// can't open the lease file, and that failure would admit the compile.
    ScriptCheck,
    /// Beneath the command of a `brokkr lock run`. Before the hatch too: this
    /// is where agents went to compile once a check had stopped them.
    LockRun,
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
    decide_with(
        || {
            let home = brokkr_lock::home::checked_home(|key| std::env::var_os(key))
                .map_err(LeaseFailure::InvalidHome)?;
            ProtocolPaths::from_home(home.as_deref()).ok_or(LeaseFailure::NoHome)
        },
        |key| std::env::var_os(key),
    )
}

/// The guard's admission decision, with filesystem locations and environment
/// lookup supplied by the caller. Production passes the current user's lock
/// paths and `var_os`; tests pass scratch paths and a fixed lookup table.
fn decide_with<F>(
    paths: impl FnOnce() -> Result<ProtocolPaths, LeaseFailure>,
    mut env: F,
) -> Decision
where
    F: FnMut(&str) -> Option<OsString>,
{
    if env(child_env::SCRIPT_CHECK_ENV).is_some_and(|v| !v.is_empty()) {
        return Decision::ScriptCheck;
    }
    if env(child_env::LOCK_RUN_ENV).is_some_and(|v| !v.is_empty()) {
        return Decision::LockRun;
    }

    // Before any lease: a hatch that needs working lock infrastructure is
    // useless exactly when it is needed.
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
    let paths = match paths() {
        Ok(paths) => paths,
        Err(error) => return Decision::Unleased(error),
    };
    let layout = LockLayout::at(&paths.lock_file);
    let dir = match layout.directory(false) {
        Ok(dir) => dir,
        Err(error) => {
            return Decision::Unleased(LeaseFailure::Io(ProtocolIo::at(
                Operation::OpenLease,
                &paths.compile_lock,
                error,
            )));
        }
    };
    let lease = match Lease::take(&paths.compile_lock, &layout, &dir) {
        Ok(lease) => lease,
        Err(error) => return Decision::Unleased(LeaseFailure::Io(error)),
    };

    let file = match layout.lock(&dir, false) {
        Ok(file) => file,
        Err(source) => {
            return Decision::Unverified {
                lease,
                cause: ProtocolIo::at(Operation::OpenHold, &paths.lock_file, source),
            };
        }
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
    brokkr_lock::probe::try_shared(std::os::fd::AsFd::as_fd(file))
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
            assert!(brokkr_rustc_args::LONG_VALUES.contains(&name), "{long}");
        }
        for letter in super::VALUE_LETTERS {
            assert!(brokkr_rustc_args::SHORT_VALUES.contains(letter), "{letter}");
        }
    }

    #[test]
    fn inherited_probe_flags_preserve_operand_boundaries() {
        for flag in super::PROBE_FLAGS {
            let letter = char::from(flag.as_bytes()[1]);
            assert!(brokkr_rustc_args::SHORT_FLAGS.contains(&letter));
        }
        for prefix in [vec!["-"], vec!["rustc", "-"]] {
            let mut battery = prefix;
            battery.extend(["--crate-name", "___", "--print=cfg"]);
            for flags in [
                &["-O"][..],
                &["-g"],
                &["--remap-path-prefix=/work=."],
                &["--remap-path-prefix", "/work=."],
            ] {
                assert_eq!(
                    classify(&args(&[&battery[..], flags].concat())),
                    Invocation::Query
                );
            }
            for flags in [
                &["-Ounknown"][..],
                &["-g", "@args"],
                &["--remap-path-prefix"],
                &["--remap-path-prefix", "@args"],
                &["-O", "--print=link-args"],
            ] {
                assert_eq!(
                    classify(&args(&[&battery[..], flags].concat())),
                    Invocation::Compile
                );
            }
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
    fn answer_reuse_is_narrower_than_admission() {
        assert!(super::reusable(&args(&["-vV"]), || false));
        assert!(!super::reusable(&args(&["rustc", "-vV"]), || true));
        let probe = |flags: &[&str]| {
            let mut words = args(&["-", "--crate-name", "___", "--print=file-names"]);
            words.extend(args(flags));
            for ty in ["bin", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"] {
                words.extend(args(&["--crate-type", ty]));
            }
            words.extend(args(&[
                "--print=sysroot",
                "--print=split-debuginfo",
                "--print=crate-name",
                "--print=cfg",
                "-Wwarnings",
            ]));
            words
        };
        let host = probe(&["-Ctarget-cpu=native", "--cfg", "custom"]);
        assert_eq!(classify(&host), Invocation::Query);
        assert!(super::reusable(&host, || true));
        assert!(!super::reusable(&host, || false));
        for flags in [
            &["--target", "a.json"][..],
            &["--sysroot", "other"],
            &["-Zcodegen-backend=plugin"],
            &["@file"],
        ] {
            assert!(!super::reusable(&probe(flags), || true));
        }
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
    use std::path::Path;

    use super::{Decision, Nonce, PrivateDir, ProtocolPaths, Refusal, decide_with, protocol};
    use brokkr_child_env as child_env;

    brokkr_test_scratch::declare!(SCRATCH, root = ".");

    const NONCE: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_NONCE: &str = "fedcba9876543210fedcba9876543210";

    fn lock_paths(name: &str, auth: Option<&str>) -> ProtocolPaths {
        let scratch = SCRATCH.dir("decision_tests", name);
        PrivateDir::create(&scratch).unwrap();

        let lock_file = scratch.join(protocol::LOCK_FILE);
        fs::write(
            &lock_file,
            format!("pid=1\nauth={}\n", auth.unwrap_or_default()),
        )
        .unwrap();

        let compile_lock = scratch.join(protocol::COMPILE_LOCK_FILE);
        File::create(&compile_lock).unwrap();
        ProtocolPaths {
            lock_file,
            compile_lock,
        }
    }

    fn vars(entries: &[(&str, &str)]) -> HashMap<String, OsString> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(*value)))
            .collect()
    }

    fn decide_with_vars(paths: &ProtocolPaths, variables: &HashMap<String, OsString>) -> Decision {
        decide_with(|| Ok(paths.clone()), |name| variables.get(name).cloned())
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
            decide_with(
                || panic!("override must skip lock path resolution"),
                |name| variables.get(name).cloned()
            ),
            Decision::Override
        ));
    }

    #[test]
    fn a_marked_process_is_refused_before_the_hatch_and_the_lock() {
        let decide = |marker: &str| {
            let variables = vars(&[(marker, "1"), (child_env::CARGO_OVERRIDE_ENV, "1")]);
            decide_with(
                || panic!("a marked process must skip lock path resolution"),
                |name| variables.get(name).cloned(),
            )
        };
        assert!(matches!(
            decide(child_env::SCRIPT_CHECK_ENV),
            Decision::ScriptCheck
        ));
        assert!(matches!(decide(child_env::LOCK_RUN_ENV), Decision::LockRun));
    }

    #[test]
    fn missing_compile_lease_fails_open() {
        let missing = SCRATCH
            .dir("decision_tests", "missing_compile_lease_fails_open")
            .join("missing");
        let paths = ProtocolPaths {
            lock_file: missing.join(protocol::LOCK_FILE),
            compile_lock: missing.join(protocol::COMPILE_LOCK_FILE),
        };
        let variables = HashMap::new();
        assert!(matches!(
            decide_with_vars(&paths, &variables),
            Decision::Unleased(_)
        ));
    }

    #[test]
    fn an_unheld_lock_admits_with_a_lease() {
        let paths = lock_paths("an_unheld_lock_admits_with_a_lease", None);
        let variables = HashMap::new();
        match decide_with_vars(&paths, &variables) {
            Decision::Idle(lease) => drop(lease),
            _ => panic!("an idle lock should admit the compiler with a lease"),
        }
    }

    #[test]
    fn an_active_hold_without_a_published_hash_refuses() {
        let paths = lock_paths("an_active_hold_without_a_published_hash_refuses", None);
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
        let paths = lock_paths(
            "a_matching_capability_is_admitted_and_a_different_one_is_refused",
            Some(auth.as_str()),
        );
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
        let paths = lock_paths("empty_manual_override_does_not_bypass_a_live_hold", None);
        let lock = hold_exclusive(&paths.lock_file);
        let variables = vars(&[(child_env::CARGO_OVERRIDE_ENV, "")]);
        match decide_with_vars(&paths, &variables) {
            Decision::Refused { lease, .. } => drop(lease),
            _ => panic!("an empty override must not bypass a live hold"),
        }
        drop(lock);
    }
}
