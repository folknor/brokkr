//! Stamp the binary's version string into a compile-time env var that
//! `cli/schema.rs` reads for `--version`.
//!
//! Composes semver (from `CARGO_PKG_VERSION`) with the short git hash and the
//! UTC build time into `BROKKR_LONG_VERSION`, e.g.
//! `0.1.0 (abc123def 2026-07-12 12:34:56 UTC)`, with a `-dirty` suffix on the
//! hash when the tree carried uncommitted changes at build time. This is what
//! makes a stale installed `brokkr` self-evident: `brokkr --version` names the
//! abbreviated commit observed when the build script ran.
//!
//! Also exports the shipped companion binary names, read from `Cargo.toml`'s
//! bin targets by source path, for `build_info::companions`.
//!
//! Falls back to `unknown` outside a checkout (e.g. a `cargo install` tarball
//! with no `.git`, or no `git` on PATH) so a release never fails to build for
//! lack of git metadata. The build time is formatted here rather than by
//! `date`, and honours `SOURCE_DATE_EPOCH` for reproducible builds.
//!
//! These reads run before the runtime child supervisor is built. A runtime
//! probe would describe the checkout that invokes the resulting binary.
//! Cargo builds from source archives and installs outside brokkr also need
//! this entry point. Git runs under one build-time budget with a bounded pipe
//! drain shared with the runtime. Git transports are disabled.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// The runtime uses the rest of the calendar API.
#[allow(dead_code)]
#[path = "src/civil_date.rs"]
mod civil_date;

#[path = "src/git/provenance.rs"]
mod provenance;

#[cfg(unix)]
#[path = "src/process/pipe_capture.rs"]
mod pipe_capture;

// The build script uses only the output name from the shared protocol.
#[allow(dead_code)]
#[path = "src/launch/protocol.rs"]
mod launch_protocol;

#[path = "src/build_info/companion_targets.rs"]
mod companion_targets;

use civil_date::{SECONDS_PER_DAY, unix_date_parts};
use provenance::{Cleanliness, short_commit, valid_object_id};

const GIT_BUDGET: Duration = Duration::from_secs(5);
const GIT_VALUE_BYTES: usize = 64 * 1024;
const GIT_STATUS_BYTES: usize = 16 * 1024 * 1024;

#[cfg(unix)]
fn git_output(args: &[&str], deadline: Instant, cap: usize) -> io::Result<Output> {
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    // Leave room inside the shared budget to kill and reap a stuck command.
    const REAP_GRACE: Duration = Duration::from_millis(100);
    let read_deadline = deadline - REAP_GRACE;
    if Instant::now() >= read_deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "build Git budget exhausted",
        ));
    }
    let mut child = Command::new("git")
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .process_group(0)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = capture_git(&mut child, read_deadline, cap);
    if let Err(error) = &result
        && error.raw_os_error() != Some(libc::ECHILD)
    {
        // The leader has not been reaped, so its PID still identifies the
        // group created by process_group(0). Signal it before trying to reap.
        if let Ok(pid) = libc::pid_t::try_from(child.id()) {
            // SAFETY: the positive, unreaped child PID names our new group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
        child.kill().ok();
        let reap_deadline = deadline.min(Instant::now() + REAP_GRACE);
        while matches!(child.try_wait(), Ok(None)) {
            let room = reap_deadline.saturating_duration_since(Instant::now());
            if room.is_zero() {
                break;
            }
            std::thread::sleep(room.min(Duration::from_millis(1)));
        }
    }
    result
}

#[cfg(unix)]
fn capture_git(
    child: &mut std::process::Child,
    deadline: Instant,
    cap: usize,
) -> io::Result<Output> {
    let mut pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing Git stdout pipe"))?;
    let mut stdout = Vec::new();
    let mut buffer = [0_u8; 8192];
    let poll_wait = || {
        let room = deadline.saturating_duration_since(Instant::now());
        (!room.is_zero()).then_some(room)
    };
    // Drain through EOF before reaping the leader. A descendant can hold
    // stdout open, and then the deadline still needs a safe group to kill.
    loop {
        let Some(n) = pipe_capture::read_until(&mut pipe, &mut buffer, poll_wait)? else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Git stdout did not close",
            ));
        };
        if n == 0 {
            break;
        }
        if n > cap - stdout.len() {
            return Err(io::Error::other(
                "Git stdout exceeded the build capture limit",
            ));
        }
        stdout.extend_from_slice(&buffer[..n]);
    }
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout,
                stderr: Vec::new(),
            });
        }
        let room = deadline.saturating_duration_since(Instant::now());
        if room.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Git did not exit"));
        }
        std::thread::sleep(room.min(Duration::from_millis(1)));
    }
}

#[cfg(not(unix))]
fn git_output(_args: &[&str], _deadline: Instant, _cap: usize) -> io::Result<Output> {
    // Hosts without these Unix process primitives use the unknown stamp.
    Err(io::ErrorKind::Unsupported.into())
}

/// Read one Git value for the build stamp or Cargo's text protocol. Strip
/// Git's terminator only: whitespace can belong to the path itself.
fn git_value(args: &[&str], deadline: Instant) -> Option<String> {
    let out = git_output(args, deadline, GIT_VALUE_BYTES).ok()?;
    if !out.status.success() {
        return None;
    }
    let value = out.stdout.strip_suffix(b"\n")?;
    let value = std::str::from_utf8(value).ok()?;
    (!value.is_empty() && !value.contains('\0')).then(|| value.to_owned())
}

/// The build time as `YYYY-MM-DD HH:MM:SS UTC`: `SOURCE_DATE_EPOCH` when set
/// (the reproducible-builds convention), otherwise the current clock.
fn build_time() -> String {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let epoch = std::env::var_os("SOURCE_DATE_EPOCH");
    build_time_at(epoch.as_deref(), SystemTime::now).unwrap_or_else(|| "unknown".to_owned())
}

fn build_time_at(epoch: Option<&OsStr>, now: impl FnOnce() -> SystemTime) -> Option<String> {
    let secs = match epoch {
        // A present override, including non-UTF-8 data, may only determine
        // the stamp from its own contents. Reading the clock would vary it.
        Some(value) => value.to_str()?.trim().parse::<i64>().ok()?,
        None => i64::try_from(now().duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()?,
    };
    let (y, mo, d) = unix_date_parts(secs);
    let rem = secs.rem_euclid(SECONDS_PER_DAY);
    Some(format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    ))
}

/// Emit `rerun-if-changed` for `path` only when it exists: cargo treats a
/// missing path as permanently stale and would rerun this script every build.
fn rerun_if_exists(path: &Path) {
    // Cargo reads UTF-8 lines and trims the value's end. Leave a hint out
    // when it would name a different path or create another directive.
    if let Some(text) = path.to_str()
        && text == text.trim_end()
        && !text.contains('\n')
        && path.exists()
    {
        println!("cargo:rerun-if-changed={text}");
    }
}

fn rerun_git_path(name: &str, deadline: Instant) {
    if let Some(path) = git_value(&["rev-parse", "--git-path", name], deadline) {
        rerun_if_exists(Path::new(&path));
    }
}

/// Compile `brokkr-launch` (`src/launch/helper_main.rs`) and hand its path to
/// the crate as `BROKKR_LAUNCH_HELPER`, with the `launch_helper` cfg set.
///
/// It is not a cargo target. A `no_std` executable cannot link under an
/// unwinding panic strategy, and cargo sets that per package, never per bin,
/// while brokkr itself must keep unwinding so its `Drop` cleanups run. So it
/// is compiled here, alone, with `-C panic=abort` and a static link with no
/// start files and no libc. `relocation-model=static` makes rustc link a
/// non-PIE executable, which needs none of the startup relocation that
/// `-nostartfiles` leaves out. brokkr embeds the bytes
/// (`crate::launch::helper`).
///
/// Only on the Linux targets whose syscalls the helper implements; elsewhere
/// the cfg stays unset and brokkr refuses the launches that need it.
fn launch_helper() {
    println!("cargo::rustc-check-cfg=cfg(launch_helper)");
    println!("cargo:rerun-if-changed=src/launch/helper_main.rs");
    println!("cargo:rerun-if-changed=src/launch/protocol.rs");
    println!("cargo:rerun-if-changed=src/launch/sha256.rs");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    // The build script runs on the host, so it gates on Cargo's target.
    // The helper's syscall tables and assembly use rustc's target_arch.
    if os != "linux" || !matches!(arch.as_str(), "x86_64" | "aarch64") {
        return;
    }
    let source = Path::new("src/launch/helper_main.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default())
        .join(launch_protocol::HELPER_NAME);
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target = std::env::var("TARGET").unwrap_or_default();
    // This required compilation can use a cross-linker or a caller-supplied
    // RUSTC outside brokkr's supervision. A fixed deadline would introduce
    // a build failure for slow toolchains that currently complete.
    let status = Command::new(rustc)
        .args([
            "--edition",
            "2024",
            "--crate-type",
            "bin",
            "--crate-name",
            "brokkr_launch",
        ])
        .args(["--target", &target])
        .args([
            "-C",
            "panic=abort",
            "-C",
            "opt-level=s",
            "-C",
            "debuginfo=0",
        ])
        .args(["-C", "relocation-model=static", "-C", "strip=symbols"])
        .args(["-C", "link-arg=-nostartfiles", "-C", "link-arg=-nostdlib"])
        .args(["-C", "link-arg=-static"])
        .args(["-D", "warnings"])
        .arg("-o")
        .arg(&out)
        .arg(source)
        .status();
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            println!(
                "cargo::error=compiling brokkr-launch ({}) failed: {s}",
                source.display()
            );
            return;
        }
        Err(e) => {
            println!("cargo::error=cannot run rustc for brokkr-launch: {e}");
            return;
        }
    }
    println!("cargo::rustc-cfg=launch_helper");
    println!("cargo::rustc-env=BROKKR_LAUNCH_HELPER={}", out.display());
}

/// Git emits branch headers before changed paths. Compare the full ID
/// reported alongside status with the one the script already observed.
fn build_status_dirty(commit: &str, status: &[u8]) -> Result<bool, &'static str> {
    let status = status
        .strip_suffix(b"\0")
        .ok_or("git status returned incomplete output")?;
    let mut observed = None;
    let mut dirty = false;
    for record in status.split(|byte| *byte == 0) {
        if let Some(id) = record.strip_prefix(b"# branch.oid ") {
            observed = Some(id);
        } else if !record.starts_with(b"# ") {
            dirty = true;
            break;
        }
    }
    match observed {
        Some(id) if id == commit.as_bytes() => Ok(dirty),
        Some(_) => Err("HEAD moved while reading git status"),
        None => Err("git status returned no commit ID"),
    }
}

fn main() {
    if let Err(error) = companion_targets::emit() {
        println!("cargo::error={error}");
        return;
    }
    launch_helper();
    let git_deadline = Instant::now() + GIT_BUDGET;
    // `--version` can still name the release when Git cannot resolve HEAD.
    // Keep the hash unknown so source archives and unborn checkouts build.
    let commit = git_value(&["rev-parse", "--verify", "HEAD^{commit}"], git_deadline)
        .filter(|id| valid_object_id(id.as_bytes()));
    let hash = commit.as_deref().map_or_else(
        || "unknown".to_owned(),
        |id| {
            // This banner describes plain Git status at build-script time.
            // A direct Cargo build has no resolved brokkr policy or locked
            // tree edits to verify. Git's configured submodule policy applies.
            let dirty = match git_output(
                &[
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--no-ahead-behind",
                    "-z",
                ],
                git_deadline,
                GIT_STATUS_BYTES,
            ) {
                Ok(out) if out.status.success() => match build_status_dirty(id, &out.stdout) {
                    Ok(dirty) => Cleanliness::from_dirty(dirty),
                    Err(cause) => Cleanliness::Unknown(format!("{cause} for brokkr's version")),
                },
                Ok(out) => Cleanliness::Unknown(format!(
                    "cannot read git status for brokkr's version ({})",
                    out.status
                )),
                Err(error) => Cleanliness::Unknown(format!(
                    "cannot run git status for brokkr's version: {error}"
                )),
            };
            if let Cleanliness::Unknown(cause) = &dirty {
                println!("cargo:warning={cause}");
            }
            format!("{}{}", short_commit(id), dirty.suffix())
        },
    );

    let semver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "unknown".to_owned());

    println!(
        "cargo:rustc-env=BROKKR_LONG_VERSION={semver} ({hash} {})",
        build_time()
    );

    // Ask Git for each path so linked worktrees and a relocated index are
    // resolved by Git. Relative answers are relative to this script's cwd,
    // the same package directory Cargo uses for rerun hints.
    //
    // - HEAD changes on checkout/switch, but NOT when a commit advances the
    //   branch it points at - that writes the ref file (or, once packed,
    //   `packed-refs`), so both are watched too.
    // - The index changes on staging and on commit.
    // - An unstaged edit changes neither, so the inputs compiled into the binary
    //   are watched directly: editing (or reverting) one reruns the script and
    //   re-reads the dirty flag. An edit to a file the binary does not contain
    //   (a note, say) can leave the flag stale, but then the binary is
    //   byte-for-byte what the clean commit would build anyway.
    //
    // Declaring any rerun-if-changed replaces cargo's default of rerunning on
    // every package file change, which is why the source inputs are listed.
    // These hints cover existing paths from Git's ordinary files backend.
    // Cargo has no ref dependency from Git, and a missing path would keep
    // every build stale. Git can change refs between these reads, so the
    // hints are best effort. Source archives also build without Git on PATH.
    for name in ["HEAD", "index", "packed-refs"] {
        rerun_git_path(name, git_deadline);
    }
    if let Some(head_ref) = git_value(&["symbolic-ref", "-q", "HEAD"], git_deadline) {
        rerun_git_path(&head_ref, git_deadline);
    }
    for input in [
        "src",
        "docs",
        "scripts",
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
    ] {
        rerun_if_exists(Path::new(input));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn supplied_epoch_is_used_without_reading_the_clock() {
        let now = || panic!("an explicit epoch must never read the wall clock");
        assert_eq!(
            build_time_at(Some(OsStr::new(" -1 ")), now).as_deref(),
            Some("1969-12-31 23:59:59 UTC")
        );
        assert_eq!(build_time_at(Some(OsStr::new("0x2a")), now), None);
        assert_eq!(
            build_time_at(Some(OsStr::new("9223372036854775808")), now),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_override_is_unusable_without_reading_the_clock() {
        use std::os::unix::ffi::OsStrExt;

        let epoch = OsStr::from_bytes(b"\xff");
        assert_eq!(
            build_time_at(Some(epoch), || panic!("the override was present")),
            None
        );
    }

    #[test]
    fn absent_override_uses_a_representable_wall_clock() {
        assert_eq!(
            build_time_at(None, || UNIX_EPOCH).as_deref(),
            Some("1970-01-01 00:00:00 UTC")
        );
        assert_eq!(
            build_time_at(None, || UNIX_EPOCH - Duration::from_nanos(1)),
            None
        );
    }
}
