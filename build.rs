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
//! bin targets by source path, for `build_info::companions`, and compiles the
//! static launch helper brokkr embeds (`launch_helper`), linting it first
//! under `cargo clippy`.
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

#[cfg(unix)]
#[path = "src/process/pipe_read.rs"]
mod pipe_read;

// The build script uses only the output name from the shared protocol.
#[allow(dead_code)]
#[path = "src/launch/protocol.rs"]
mod launch_protocol;

#[path = "src/build_info/companion_targets.rs"]
mod companion_targets;

#[path = "src/build_info/helper_lint.rs"]
mod helper_lint;

// Never compiled here: `launch_helper` builds the helper as its own crate.
// The declaration exists for rustfmt, which follows module declarations
// whatever their cfg, so `cargo fmt` formats the helper and the gate's format
// check covers it like every other source file.
#[cfg(false)]
#[path = "src/launch/helper_main.rs"]
mod launch_helper_source;

use brokkr_provenance::{Cleanliness, short_commit, valid_object_id};
use civil_date::{SECONDS_PER_DAY, unix_date_parts};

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
    let mut command = Command::new("git");
    for name in brokkr_child_env::GIT_REPOSITORY_ENV {
        command.env_remove(name);
    }
    let mut child = command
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
        let n = match pipe_read::read_until(&mut pipe, &mut buffer, poll_wait)? {
            pipe_read::PipeRead::Data(n) => n,
            pipe_read::PipeRead::Eof => break,
            pipe_read::PipeRead::Stopped => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Git stdout did not close",
                ));
            }
        };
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
/// Only on the targets `launch_protocol::helper_supported` admits; elsewhere
/// the cfg stays unset and brokkr refuses the launches that need it. The
/// built file is checked by `launch_protocol::check_helper_elf` before it is
/// embedded, so a linker that ignored `-static`, or produced another
/// machine's code, fails the build instead of a launch.
///
/// The toolchain contract: Cargo's `RUSTC` for the target, run directly, and
/// Cargo's resolved target linker (`RUSTC_LINKER`, from `target.TRIPLE.linker`)
/// when one is configured, so a cross build links the helper with the linker
/// that links everything else. Not `RUSTC_WRAPPER`, and not the encoded
/// rustflags: the helper's codegen and link flags are its contract, and a
/// forwarded `-C panic`, relocation model, link argument or `--cfg` would
/// change or break the executable this function validates. A wrapper may do
/// anything to a compile, so it is not given this one either. A linker set
/// only through `-C linker` in rustflags is not seen here.
///
/// Not being a Cargo target, the helper is outside `cargo clippy`, so under
/// Clippy (a `clippy-driver` workspace wrapper) this also lints it with the
/// manifest's lint table before building it ([`lint_helper`]). The lint pass
/// is a check of the source; the artifact is still built as above.
fn launch_helper() {
    println!("cargo::rustc-check-cfg=cfg(launch_helper)");
    println!("cargo:rerun-if-changed=src/launch/helper_main.rs");
    println!("cargo:rerun-if-changed=src/launch/protocol.rs");
    println!("cargo:rerun-if-changed=src/launch/sha256.rs");
    let cfg = |key: &str| std::env::var(format!("CARGO_CFG_TARGET_{key}")).unwrap_or_default();
    let (os, arch) = (cfg("OS"), cfg("ARCH"));
    // The build script runs on the host, so it gates on Cargo's target.
    // The helper's syscall tables and assembly use rustc's target cfg.
    if !launch_protocol::helper_supported(&os, &arch, &cfg("POINTER_WIDTH"), &cfg("ENDIAN")) {
        return;
    }
    let source = Path::new("src/launch/helper_main.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default())
        .join(launch_protocol::HELPER_NAME);
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let target = std::env::var("TARGET").unwrap_or_default();
    let linker = std::env::var_os("RUSTC_LINKER").filter(|l| !l.is_empty());
    let direct = linker.as_deref().is_some_and(direct_linker);
    // One compile spec for the shipped build and the Clippy pass; only the
    // emitted kind, the output and the lint flags differ between them.
    let mut command = Command::new(rustc);
    command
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
        .args(["-C", "relocation-model=static", "-C", "strip=symbols"]);
    if let Some(linker) = &linker {
        let mut arg = std::ffi::OsString::from("linker=");
        arg.push(linker);
        command.arg("-C").arg(arg);
    }
    if !direct {
        command.args(["-C", "link-arg=-nostartfiles"]);
    }
    command.args(["-C", "link-arg=-nostdlib", "-C", "link-arg=-static"]);
    // musl targets default to crt-static, for which rustc puts its own
    // self-contained CRT objects on the link line; -nostartfiles cannot
    // remove those.
    if cfg("ENV") == "musl" {
        command.args(["-C", "link-self-contained=no"]);
    }
    let spec: Vec<std::ffi::OsString> = command.get_args().map(OsStr::to_owned).collect();
    let driver = std::env::var_os("RUSTC_WORKSPACE_WRAPPER")
        .map(PathBuf::from)
        .filter(|w| helper_lint::is_clippy_driver(w));
    if let Some(driver) = driver
        && let Err(lines) = lint_helper(&driver, &spec, source)
    {
        for line in lines {
            println!("cargo::error={line}");
        }
        return;
    }
    // This required compilation can use a cross-linker or a caller-supplied
    // RUSTC outside brokkr's supervision. A fixed deadline would introduce
    // a build failure for slow toolchains that currently complete.
    let status = command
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
    let checked = std::fs::read(&out)
        .map_err(|e| e.to_string())
        .and_then(|elf| launch_protocol::check_helper_elf(&elf, &arch).map_err(str::to_owned));
    if let Err(e) = checked {
        println!(
            "cargo::error=the built brokkr-launch ({}) is unusable: {e}",
            out.display()
        );
        return;
    }
    println!("cargo::rustc-cfg=launch_helper");
    println!("cargo::rustc-env=BROKKR_LAUNCH_HELPER={}", out.display());
}

/// rustc infers a direct linker from the file stem (ld, ld.lld, ld.bfd and
/// ld.gold all stem to ld); a direct linker takes no compiler-driver option
/// such as -nostartfiles. Any other name gets the driver flavor rustc gives
/// every other unit, so it gets the driver arguments.
fn direct_linker(linker: &OsStr) -> bool {
    let stem = Path::new(linker)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    // rustc drops a version suffix first: lld-19 is lld.
    let stem = match stem.rsplit_once('-') {
        Some((name, version))
            if !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit() || b == b'.') =>
        {
            name
        }
        _ => stem,
    };
    stem == "ld" || stem.ends_with("-ld") || stem == "lld" || stem == "rust-lld"
}

/// The Clippy pass over the helper under `cargo clippy` (`helper_lint` says
/// which flags and why): a metadata-only compile of the shipped spec through
/// the driver, run standalone so it compiles with its own linked compiler as
/// it does for every unit Cargo hands it. Diagnostics from a build-script
/// child reach no one unless the script fails, so any output fails it, the
/// rule the brokkr gate applies to every other Clippy diagnostic.
fn lint_helper(
    driver: &Path,
    spec: &[std::ffi::OsString],
    source: &Path,
) -> Result<(), Vec<String>> {
    let manifest = companion_targets::read_manifest()
        .map_err(|e| e.to_string())
        .and_then(|text| toml::from_str::<toml::Table>(&text).map_err(|e| e.to_string()))
        .map_err(|e| {
            vec![format!(
                "cannot read Cargo.toml lints for brokkr-launch: {e}"
            )]
        })?;
    let manifest_flags = helper_lint::manifest_lint_flags(&manifest).map_err(|e| vec![e])?;
    let controls = std::env::var("CLIPPY_ARGS")
        .map(|args| helper_lint::lint_controls(&args))
        .unwrap_or_default();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default())
        .join("brokkr_launch_clippy.rmeta");
    let output = Command::new(driver)
        .args(spec)
        .args(["--emit=metadata", "--error-format=human", "--color=never"])
        .arg("-o")
        .arg(&out)
        .args(manifest_flags)
        .args(controls)
        .arg(source)
        .env_remove("CLIPPY_ARGS")
        .output()
        .map_err(|e| {
            vec![format!(
                "cannot run {} for brokkr-launch: {e}",
                driver.display()
            )]
        })?;
    if output.status.success() && output.stderr.is_empty() {
        return Ok(());
    }
    let mut lines = vec![format!(
        "clippy on brokkr-launch ({}) reported findings ({})",
        source.display(),
        output.status
    )];
    lines.extend(
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::to_owned),
    );
    Err(lines)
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
        "crates",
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
