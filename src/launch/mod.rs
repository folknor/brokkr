//! How brokkr launches a program it built: cargo computes the environment,
//! brokkr validates and takes the last hop.
//!
//! A launch cargo performs (plain `run`, `run --commit`) is a `cargo run` of
//! the build's recipe with `brokkr-launch` passed as the exact-target runner.
//! Cargo builds the program's whole launch environment from what it actually
//! receives (loader path, `[env]`, `CARGO_*`, build-script `rustc-env`, the
//! rustup proxy's variables, a live jobserver) and execs the helper in its
//! place. The helper changes to the plan's directory, writes a receipt and
//! execs the user's runner, if any, then the program, under the same PID.
//! Direct launches use cargo's recorded environment with explicit additions
//! (see [`probed`]), which describe the peers built for the program
//! ([`peers`]).
//!
//! - [`helper`]: the embedded static helper and its copy on disk.
//! - [`runner`]: the preflight that proves the runner override wins.
//! - [`Prepared`]: one launch's plan file, receipt, failure channel and
//!   `--config` argument.
//!
//! `docs/commands/run.md` ("How a program is launched") is the contract.

use crate::output::ConsoleSession;
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::linux::net::SocketAddrExt as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::maintenance::{Candidate, Location, Scan};

use self::protocol::PLAN_MAX;

pub(crate) mod helper;
pub(crate) mod peers;
pub(crate) mod probed;
pub(crate) mod protocol;
pub(crate) mod runner;

/// The launch plan and receipt namespace, also used for crash recovery.
const PLANS_DIR: &str = "plans";

/// Plans and receipts live for one locked launch.
pub(crate) fn scan_leftovers(scan: &mut Scan<'_>, launch: &Location) {
    scan.matching(&launch.join(PLANS_DIR), Candidate::Leftover, |_, kind| {
        kind.is_file()
    });
    probed::scan_leftovers(scan, launch);
}

/// What the helper does after Cargo hands over.
#[derive(Debug)]
pub(crate) struct CargoPlan {
    /// The directory the program runs in. `None` keeps Cargo's.
    pub(crate) cwd: Option<PathBuf>,
    /// The user's runner argv, program first. Empty when none applies.
    pub(crate) runner: Vec<OsString>,
}

#[derive(Clone, Copy)]
enum WirePlan<'a> {
    Cargo(&'a CargoPlan),
    Peer(&'a PeerPlan),
}

/// A peer launch merges: the peer's record (`sets`), overlaid with what its
/// caller changed relative to `base`, the exact environment brokkr started
/// the outer program with. The live jobserver keys are kept as the caller
/// has them and [`brokkr_child_env::peer_pinned_keys`] as the record has them.
#[derive(Debug)]
pub(crate) struct PeerPlan {
    /// The peer's absolute snapshot.
    pub(crate) exe: PathBuf,
    pub(crate) base: Vec<(OsString, OsString)>,
    /// The peer's recorded environment.
    pub(crate) sets: Vec<(OsString, OsString)>,
}

/// One prepared launch: the plan on disk, where its receipt will appear, and
/// the `--config` argument that makes cargo run the helper. Dropping it closes
/// the failure channel and removes both files.
#[derive(Debug)]
pub(crate) struct Prepared {
    console: ConsoleSession,
    plan: PathBuf,
    receipt: PathBuf,
    config_arg: String,
    failures: Option<FailureChannel>,
}

/// Evidence the helper recorded for this invocation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Receipt {
    /// The helper opened the receipt and recorded arrival.
    Arrived,
    /// The helper reached the exec phase with no failure recorded.
    Exec,
    /// The helper recorded a setup failure and gave details on stderr.
    SetupFailed,
    /// The helper recorded an exec-phase failure and gave details on stderr.
    ExecFailed,
    /// The helper left no receipt, including when it could not create one.
    Missing,
}

impl Receipt {
    /// The error is the zero-based byte offset of the unexpected record.
    fn parse(bytes: &[u8]) -> Result<Self, usize> {
        let tail = bytes
            .strip_prefix(protocol::RECEIPT_ARRIVED)
            .ok_or(0usize)?;
        let (exec, tail) = match tail.strip_prefix(protocol::RECEIPT_EXEC) {
            Some(tail) => (true, tail),
            None => (false, tail),
        };
        match (exec, tail) {
            (false, []) => Ok(Self::Arrived),
            (true, []) => Ok(Self::Exec),
            (false, protocol::RECEIPT_FAILED) => Ok(Self::SetupFailed),
            (true, protocol::RECEIPT_FAILED) => Ok(Self::ExecFailed),
            _ => Err(bytes.len() - tail.len()),
        }
    }
}

impl Prepared {
    /// Write `plan` for a cargo invocation whose runner key is
    /// `target.TRIPLE.runner`; `string` writes the override as a string, to
    /// replace a user's string-valued runner without cargo's merge error.
    pub(crate) fn new(
        console: &ConsoleSession,
        plan: &CargoPlan,
        triple: &str,
        string: bool,
    ) -> Result<Self, DevError> {
        let helper = helper::path(console)?;
        let launch = crate::user_dirs::launch_dir().ok_or_else(|| {
            DevError::Config("cannot write a launch plan: $HOME is not set".into())
        })?;
        let base = launch.join(PLANS_DIR);
        std::fs::create_dir_all(&base)?;
        let id = brokkr_lock::RunToken::try_mint()?;
        let stem = id.as_str();
        let plan_path = base.join(format!("{stem}.plan"));
        let receipt = with_suffix(&plan_path, protocol::RECEIPT_SUFFIX);
        let config_arg = runner_config(triple, &helper, protocol::PLAN_MODE, &plan_path, string)?;
        write_plan(
            console,
            &plan_path,
            &receipt,
            &encode_wire(WirePlan::Cargo(plan))?,
        )?;
        Ok(Self {
            console: console.clone(),
            failures: FailureChannel::bind(&plan_path),
            plan: plan_path,
            receipt,
            config_arg,
        })
    }

    /// `--config` and its value, for the cargo invocation that launches.
    pub(crate) fn config_args(&self) -> [String; 2] {
        ["--config".into(), self.config_arg.clone()]
    }

    /// Classify the helper's evidence once cargo has returned.
    pub(crate) fn receipt(&self) -> Result<Receipt, DevError> {
        if let Some(failure) = self.failures.as_ref().and_then(FailureChannel::read) {
            return Ok(failure);
        }
        // The longest valid receipt bounds the read; anything longer or not a
        // regular file is malformed rather than something to wait on.
        let limit = (protocol::RECEIPT_ARRIVED.len()
            + protocol::RECEIPT_EXEC.len()
            + protocol::RECEIPT_FAILED.len()) as u64;
        match crate::fs_probe::read_regular(
            &self.receipt,
            crate::fs_probe::LeafSymlinks::Reject,
            limit,
        ) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Receipt::Missing),
            Ok(None) => Err(DevError::Internal(format!(
                "brokkr-launch's receipt {} is not a regular file",
                crate::output::path(&self.receipt)
            ))),
            Err(e) => Err(DevError::Internal(format!(
                "cannot read brokkr-launch's receipt {}: {e}",
                crate::output::path(&self.receipt)
            ))),
            Ok(Some(bytes)) => Receipt::parse(&bytes).map_err(|offset| {
                DevError::Internal(format!(
                    "malformed brokkr-launch receipt {} at byte {offset}",
                    crate::output::path(&self.receipt)
                ))
            }),
        }
    }
}

/// Independent helper failure evidence. The abstract address needs no file
/// and Cargo need not preserve an extra descriptor. The on-disk receipt is
/// still usable if socket creation or delivery is unavailable.
#[derive(Debug)]
struct FailureChannel(UnixListener);

impl FailureChannel {
    fn bind(plan: &Path) -> Option<Self> {
        let name = protocol::failure_socket_name(plan.as_os_str().as_bytes())?;
        let addr = SocketAddr::from_abstract_name(name).ok()?;
        let listener = UnixListener::bind_addr(&addr).ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(Self(listener))
    }

    fn read(&self) -> Option<Receipt> {
        // The helper has exited and its byte is ready. Bound this in case an
        // unrelated local client is also connecting to the abstract address.
        for _ in 0..16 {
            let (mut stream, _) = self.0.accept().ok()?;
            if !same_user(&stream) || stream.set_nonblocking(true).is_err() {
                continue;
            }
            let mut byte = [0];
            if stream.read_exact(&mut byte).is_ok() {
                match byte[0] {
                    protocol::SETUP_FAILURE => return Some(Receipt::SetupFailed),
                    protocol::EXEC_FAILURE => return Some(Receipt::ExecFailed),
                    _ => {}
                }
            }
        }
        None
    }
}

fn same_user(stream: &UnixStream) -> bool {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let Ok(mut len) = libc::socklen_t::try_from(std::mem::size_of::<libc::ucred>()) else {
        return false;
    };
    // SAFETY: the socket and both output pointers are live for the call.
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut len,
        ) == 0
            && credentials.uid == libc::geteuid()
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let console = &self.console;
        // Keep the plan's claim until the receipt is gone.
        for path in [&self.receipt, &self.plan] {
            remove_launch_file(console, path);
        }
    }
}

fn remove_launch_file(console: &ConsoleSession, path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => console.warn(&format!(
            "could not remove launch file {}: {e}",
            crate::output::path(path)
        )),
    }
}

/// Claim the pair by creating the plan exclusively. The helper creates the
/// receipt exclusively when it starts. Refuse a name with an existing receipt
/// so it can never be mistaken for evidence of this launch.
fn write_plan(
    console: &ConsoleSession,
    plan: &Path,
    receipt: &Path,
    body: &[u8],
) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(plan)?;
    let wrote = match std::fs::symlink_metadata(receipt) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "a launch receipt already exists at {}",
                crate::output::path(receipt)
            ),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => file.write_all(body),
        Err(e) => Err(e),
    };
    if wrote.is_err() {
        drop(file);
        remove_launch_file(console, plan);
    }
    wrote
}

fn encode(peer: &PeerPlan) -> Result<Vec<u8>, DevError> {
    encode_wire(WirePlan::Peer(peer))
}

/// The magic followed by NUL-terminated tag and value pairs. Values retain
/// their OS bytes, including paths and environment values outside UTF-8.
fn encode_wire(plan: WirePlan<'_>) -> Result<Vec<u8>, DevError> {
    let mut out = protocol::PLAN_MAGIC.to_vec();
    let mut push = |tag: &[u8], value: &OsStr| -> Result<(), DevError> {
        let bytes = value.as_bytes();
        if bytes.contains(&0) {
            return Err(DevError::Refused(format!(
                "a launch {} contains a NUL byte, which no process argument can carry",
                String::from_utf8_lossy(tag)
            )));
        }
        out.extend_from_slice(tag);
        out.push(0);
        out.extend_from_slice(bytes);
        out.push(0);
        Ok(())
    };
    let entry = |key: &OsStr, value: &OsStr| -> Result<OsString, DevError> {
        if !protocol::valid_env_key(key.as_bytes()) {
            return Err(DevError::Internal(format!(
                "launch variable name {key:?} is empty or contains `=`"
            )));
        }
        let mut entry = key.to_owned();
        entry.push("=");
        entry.push(value);
        Ok(entry)
    };
    match plan {
        WirePlan::Cargo(plan) => {
            if let Some(cwd) = &plan.cwd {
                push(protocol::CWD, cwd.as_os_str())?;
            }
            for arg in &plan.runner {
                push(protocol::RUNNER, arg)?;
            }
        }
        WirePlan::Peer(peer) => {
            let sets = &peer.sets;
            if !peer.exe.is_absolute() {
                return Err(DevError::Internal("invalid peer launch plan".into()));
            }
            let mut seen = std::collections::HashSet::new();
            for (key, _) in sets {
                if !seen.insert(key) {
                    return Err(DevError::Internal(format!(
                        "launch variable {key:?} is set twice"
                    )));
                }
            }
            seen.clear();
            if !peer.base.iter().all(|(key, _)| seen.insert(key)) {
                return Err(DevError::Internal(
                    "a peer plan's base repeats a key".into(),
                ));
            }
            push(protocol::EXE, peer.exe.as_os_str())?;
            push(protocol::ENV, OsStr::from_bytes(protocol::MERGE))?;
            // The outer snapshot is restamped with its own cohort and
            // capability at spawn, after this base was taken. Every key that
            // stamp writes or removes is pinned, so the peer takes the
            // record's value and the restamp never reads as a caller change.
            // The two processes can therefore carry different cohorts.
            for key in brokkr_child_env::JOBSERVER_KEYS {
                push(protocol::KEEP, OsStr::new(key))?;
            }
            for key in brokkr_child_env::peer_pinned_keys() {
                push(protocol::PIN, OsStr::new(key))?;
            }
            for (key, value) in &peer.base {
                push(protocol::BASE, &entry(key, value)?)?;
            }
            for (key, value) in sets {
                push(protocol::SET, &entry(key, value)?)?;
            }
        }
    }
    if out.len() > PLAN_MAX {
        return Err(DevError::Refused(format!(
            "the launch plan is {} bytes, more than the launch helper reads ({PLAN_MAX})",
            out.len()
        )));
    }
    Ok(out)
}

/// `target.TRIPLE.runner=[HELPER, MODE, FILE]` as one `--config` value,
/// or with `string` the same words as one space-separated string, which cargo
/// splits on whitespace. TOML carries only UTF-8, so a helper or plan path
/// that is not refuses, as does whitespace in one under the string form;
/// both live under the per-user launch directory.
fn runner_config(
    triple: &str,
    helper: &Path,
    mode: &str,
    file: &Path,
    string: bool,
) -> Result<String, DevError> {
    let text = |p: &Path| -> Result<String, DevError> {
        let s = p.to_str().ok_or_else(|| {
            DevError::Config(format!(
                "{} is not UTF-8, so cargo's --config cannot name it",
                crate::output::path(p)
            ))
        })?;
        if string && s.bytes().any(|b| b.is_ascii_whitespace()) {
            return Err(DevError::Config(format!(
                "{} contains whitespace, which a string-valued cargo runner cannot carry",
                crate::output::path(p)
            )));
        }
        Ok(s.to_owned())
    };
    // The receiver uses its executable basename to choose its mode.
    if helper.file_name() != Some(OsStr::new(protocol::HELPER_NAME)) {
        return Err(DevError::Internal(format!(
            "unexpected launch helper basename at {}",
            crate::output::path(helper)
        )));
    }
    let (helper, file) = (text(helper)?, text(file)?);
    let value = if string {
        toml::Value::String(format!("{helper} {mode} {file}"))
    } else {
        toml::Value::Array(vec![
            toml::Value::String(helper),
            toml::Value::String(mode.into()),
            toml::Value::String(file),
        ])
    };
    Ok(format!("target.{triple}.runner={value}"))
}

#[cfg(all(test, launch_helper))]
fn write_test_helper(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, include_bytes!(env!("BROKKR_LAUNCH_HELPER")))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn a_launch_plan_never_reuses_an_existing_plan_or_receipt() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("launch", "exclusive_plan");
        let plan = root.join("id.plan");
        let receipt = root.join("id.plan.receipt");
        write_plan(console, &plan, &receipt, b"existing plan").unwrap();
        let err = write_plan(console, &plan, &receipt, b"new plan").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&plan).unwrap(), b"existing plan");
        std::fs::remove_file(&plan).unwrap();

        std::os::unix::fs::symlink("missing", &receipt).unwrap();
        let err = write_plan(console, &plan, &receipt, b"new plan").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!plan.exists());
        assert_eq!(std::fs::read_link(&receipt).unwrap(), Path::new("missing"));
    }

    #[test]
    fn a_receipt_distinguishes_arrival_exec_failure_and_partial_records() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("launch", "receipt-record");
        let prepared = Prepared {
            console: console.clone(),
            plan: root.join("id.plan"),
            receipt: root.join("id.plan.receipt"),
            config_arg: String::new(),
            failures: None,
        };
        assert_eq!(prepared.receipt().unwrap(), Receipt::Missing);
        for (bytes, state) in [
            (b"arrived\n".as_slice(), Receipt::Arrived),
            (b"arrived\nexec\n", Receipt::Exec),
            (b"arrived\nfailed\n", Receipt::SetupFailed),
            (b"arrived\nexec\nfailed\n", Receipt::ExecFailed),
        ] {
            std::fs::write(&prepared.receipt, bytes).unwrap();
            assert_eq!(prepared.receipt().unwrap(), state);
        }
        for (bytes, offset) in [
            (b"".as_slice(), 0),
            (b"arrive", 0),
            (b"arrived\nexe", 8),
            (b"arrived\nexec\nfail", 13),
            (b"arrived\nexec\nexec\n", 13),
        ] {
            std::fs::write(&prepared.receipt, bytes).unwrap();
            assert!(matches!(
                prepared.receipt(),
                Err(DevError::Internal(message))
                    if message.contains("id.plan.receipt")
                        && message.ends_with(&format!("at byte {offset}"))
            ));
        }
        std::fs::remove_file(&prepared.receipt).unwrap();
        std::fs::create_dir(&prepared.receipt).unwrap();
        assert!(matches!(
            prepared.receipt(),
            Err(DevError::Internal(message))
                if message.contains("not a regular file") && message.contains("id.plan.receipt")
        ));
        std::fs::remove_dir(&prepared.receipt).unwrap();
        // One byte past the longest valid receipt is refused before parsing.
        std::fs::write(&prepared.receipt, b"arrived\nexec\nfailed\n\n").unwrap();
        assert!(matches!(
            prepared.receipt(),
            Err(DevError::Internal(message))
                if message.contains("cannot read") && message.contains("byte file limit")
        ));
        std::fs::remove_file(&prepared.receipt).unwrap();
    }

    #[cfg(launch_helper)]
    #[test]
    fn missing_plan_is_one_escaped_line() {
        let root = crate::test_scratch::SCRATCH.dir("launch", "missing-plan");
        let helper = root.join("brokkr-launch");
        write_test_helper(&helper).unwrap();
        let output = std::process::Command::new(helper)
            .current_dir(&root)
            .env_clear()
            .arg("--plan")
            // Two- to four-byte characters, then an escaped C1 control, a
            // surrogate, an overlong form and a cut-off character.
            .arg(OsStr::from_bytes(
                b"missing\n\\\xfe\xff\xc3\xb8\xe7\x95\x8c\xf0\x9f\xa6\x80\
                  \xc2\x9b\xed\xa0\x80\xc0\xaf\xe7\x95",
            ))
            .arg("/bin/true")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127));
        assert_eq!(
            output.stderr,
            b"brokkr-launch: cannot open the plan: missing\\n\\\\\\xfe\\xff\
              \xc3\xb8\xe7\x95\x8c\xf0\x9f\xa6\x80\
              \\xc2\\x9b\\xed\\xa0\\x80\\xc0\\xaf\\xe7\\x95 (errno 2)\n"
        );
    }

    #[cfg(launch_helper)]
    #[test]
    fn the_helper_distinguishes_setup_failure_exec_failure_and_program_exit() {
        let console = &crate::output::ConsoleSession::new();
        let root = crate::test_scratch::SCRATCH.dir("launch", "plan-round-trip");
        let cwd = root.join("live directory");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("marker"), "present").unwrap();
        let helper = root.join("brokkr-launch");
        write_test_helper(&helper).unwrap();
        let mut body = encode_wire(WirePlan::Cargo(&CargoPlan {
            cwd: Some(cwd),
            runner: Vec::new(),
        }))
        .unwrap();
        // Exercise the helper's existing wire support for an inherited key.
        body.extend_from_slice(b"set\0MARKER=from plan\0");

        for (name, args, bytes, stdout) in [
            (
                "success",
                vec![
                    "/bin/sh",
                    "-c",
                    "test -f marker && printf %s \"$MARKER\"; exit 127",
                ],
                b"arrived\nexec\n".as_slice(),
                b"from plan".as_slice(),
            ),
            ("setup-failure", vec![], b"arrived\nfailed\n", b""),
            (
                "exec-failure",
                vec!["./absent"],
                b"arrived\nexec\nfailed\n",
                b"",
            ),
        ] {
            let plan = root.join(format!("{name}.plan"));
            let receipt = root.join(format!("{name}.plan.receipt"));
            write_plan(console, &plan, &receipt, &body).unwrap();
            let output = std::process::Command::new(&helper)
                .current_dir(&root)
                .env_clear()
                .arg("--plan")
                .arg(&plan)
                .args(args)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(127), "{name}: {output:?}");
            assert_eq!(output.stdout, stdout, "{name}: {output:?}");
            assert_eq!(std::fs::read(receipt).unwrap(), bytes, "{name}");
        }
    }

    /// A bare runner is searched as glibc's execvp searches: an empty entry
    /// is the bare name, a script with no `#!` line runs under `/bin/sh`
    /// with the candidate as `$0`, and a relative entry is anchored to the
    /// directory cargo started the helper in when the plan changes directory,
    /// even with an absolute target that never needs that directory itself.
    #[cfg(launch_helper)]
    #[test]
    fn the_helper_searches_a_bare_runner_as_execvp_does() {
        let console = &crate::output::ConsoleSession::new();
        use std::os::unix::fs::PermissionsExt as _;
        let root = crate::test_scratch::SCRATCH.dir("launch", "runner-search");
        // The helper and the shell report directories as getcwd does.
        let root = root.canonicalize().unwrap();
        let live = root.join("live");
        std::fs::create_dir_all(root.join("tools")).unwrap();
        std::fs::create_dir(&live).unwrap();
        let helper = root.join("brokkr-launch");
        write_test_helper(&helper).unwrap();
        for script in [root.join("tools/tool"), root.join("tool")] {
            std::fs::write(&script, "printf '%s|%s' \"$0\" \"$PWD\"\nexit 127\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (name, cwd, path, stdout) in [
            (
                "empty-entry",
                None,
                ":/bin",
                format!("tool|{}", root.display()),
            ),
            (
                "anchored",
                Some(live.clone()),
                "tools:/bin",
                format!("{}/tools/tool|{}", root.display(), live.display()),
            ),
        ] {
            let body = encode_wire(WirePlan::Cargo(&CargoPlan {
                cwd,
                runner: vec!["tool".into()],
            }))
            .unwrap();
            let plan = root.join(format!("{name}.plan"));
            let receipt = root.join(format!("{name}.plan.receipt"));
            write_plan(console, &plan, &receipt, &body).unwrap();
            let output = std::process::Command::new(&helper)
                .current_dir(&root)
                .env_clear()
                .env("PATH", path)
                .arg("--plan")
                .arg(&plan)
                .arg("/bin/true")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(127), "{name}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                stdout,
                "{name}: {output:?}"
            );
        }
    }

    #[cfg(launch_helper)]
    #[test]
    fn the_helper_rejects_duplicate_scalar_fields_and_relative_peer_paths() {
        let root = crate::test_scratch::SCRATCH.dir("launch", "invalid-wire-plan");
        let helper = root.join("brokkr-launch");
        write_test_helper(&helper).unwrap();
        for (tag, repeated) in [
            ("cwd", b"cwd\0/a\0cwd\0/b\0".as_slice()),
            ("exe", b"exe\0/a\0exe\0/b\0"),
            ("env", b"env\0inherit\0env\0merge\0"),
        ] {
            let plan = root.join(format!("{tag}.plan"));
            std::fs::write(&plan, [protocol::PLAN_MAGIC, repeated].concat()).unwrap();
            let output = std::process::Command::new(&helper)
                .env_clear()
                .arg("--plan")
                .arg(&plan)
                .arg("/bin/sh")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(127));
            assert_eq!(
                output.stderr,
                format!("brokkr-launch: a plan entry is repeated: {tag}\n").as_bytes()
            );
        }
        let peer = root.join("peer");
        std::fs::copy(&helper, &peer).unwrap();
        std::fs::write(
            root.join("peer.brokkr-plan"),
            b"brokkr-launch-plan-v1\0exe\0bin/sh\0env\0merge\0",
        )
        .unwrap();
        let output = std::process::Command::new(peer)
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127));
        assert_eq!(
            output.stderr,
            b"brokkr-launch: a peer plan requires an absolute executable: bin/sh\n"
        );
    }

    #[test]
    fn a_plan_encodes_as_nul_terminated_pairs() {
        let plan = CargoPlan {
            cwd: Some("/live tree".into()),
            runner: vec!["/usr/bin/valgrind".into(), "-q".into()],
        };
        let bytes = encode_wire(WirePlan::Cargo(&plan)).unwrap();
        assert_eq!(
            bytes,
            b"brokkr-launch-plan-v1\0cwd\0/live tree\0runner\0/usr/bin/valgrind\0runner\0-q\0"
                .to_vec()
        );
        let nul = CargoPlan {
            cwd: Some(OsString::from_vec(b"a\0b".to_vec()).into()),
            runner: Vec::new(),
        };
        assert!(encode_wire(WirePlan::Cargo(&nul)).is_err());
        let twice = PeerPlan {
            exe: "/peer".into(),
            base: Vec::new(),
            sets: vec![
                ("BROKKR_X".into(), "1".into()),
                ("BROKKR_X".into(), "2".into()),
            ],
        };
        assert!(encode(&twice).is_err());
    }

    /// Cargo parses the part after `=` as a TOML value; the quoting style is
    /// the serializer's to choose, so compare what it parses to.
    fn parsed(arg: &str) -> toml::Value {
        let (key, value) = arg.split_once('=').unwrap();
        assert_eq!(key, "target.x86_64-unknown-linux-gnu.runner");
        let table: toml::Table = format!("v = {value}").parse().unwrap();
        table["v"].clone()
    }

    #[test]
    fn the_runner_override_takes_the_form_it_replaces() {
        let triple = "x86_64-unknown-linux-gnu";
        let list = runner_config(
            triple,
            Path::new("/h/brokkr-launch"),
            "--plan",
            Path::new("/p/\"x\".plan"),
            false,
        )
        .unwrap();
        let argv: Vec<String> = parsed(&list)
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(argv, ["/h/brokkr-launch", "--plan", "/p/\"x\".plan"]);

        let string = runner_config(
            triple,
            Path::new("/h/brokkr-launch"),
            "--plan",
            Path::new("/p/x.plan"),
            true,
        )
        .unwrap();
        assert_eq!(
            parsed(&string).as_str(),
            Some("/h/brokkr-launch --plan /p/x.plan")
        );
        assert!(
            runner_config(
                triple,
                Path::new("/h/a b/brokkr-launch"),
                "--plan",
                Path::new("/p/x.plan"),
                true
            )
            .is_err()
        );
        assert!(matches!(
            runner_config(
                triple,
                Path::new("/h/peer"),
                "--plan",
                Path::new("/p/x.plan"),
                false,
            ),
            Err(DevError::Internal(message)) if message.contains("unexpected launch helper basename")
        ));
        let probe = runner_config(
            triple,
            Path::new("/h/brokkr-launch"),
            "--probe",
            Path::new("/p/out"),
            true,
        )
        .unwrap();
        assert_eq!(
            parsed(&probe).as_str(),
            Some("/h/brokkr-launch --probe /p/out")
        );
    }

    use std::os::unix::ffi::OsStringExt;
}
