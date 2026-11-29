//! Test-only: running one install-step test inside a private user and mount
//! namespace, where it may mount tmpfs and bind mounts under its scratch.
//!
//! The test re-executes its own test binary through util-linux `unshare`
//! (`--user --map-root-user --mount --propagation private`), filtered to
//! exactly itself, so the namespace is set up by a fresh process rather than
//! in a callback after `fork` in this multithreaded one. The child runs the
//! test body; the parent requires the filter to have run exactly one passing
//! test. Where the host refuses the namespace (no `unshare`, unprivileged
//! user namespaces disabled or restricted), the parent says so on stderr and
//! the test passes having checked nothing: mounting needs that capability,
//! and the gate runs on hosts that do not all grant it. Only the kernel's
//! refusal skips; with `BROKKR_TEST_REQUIRE_USERNS` set, a skip fails, for a
//! host known to grant it.

#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)]

use std::ffi::CString;
use std::io;
use std::path::Path;

const INNER: &str = "BROKKR_TEST_INSTALL_USERNS";

/// Whether the caller is the namespaced child and should run its body.
/// Outside, runs `test` (its path from `module_path!()` plus its name) in
/// the namespace and returns `false`.
pub(super) fn inside(module: &str, name: &str) -> bool {
    if std::env::var_os(INNER).is_some() {
        // The marker alone authorizes nothing: an inherited one would mount
        // in the caller's own namespace.
        let map = std::fs::read_to_string("/proc/self/uid_map").unwrap_or_default();
        let fields: Vec<&str> = map.split_whitespace().collect();
        assert!(
            fields.len() == 3 && fields[0] == "0" && fields[2] == "1",
            "{INNER} is set outside the namespace this fixture makes (uid_map {map:?})"
        );
        return true;
    }
    let test = match module.split_once("::") {
        Some((_crate, rest)) => format!("{rest}::{name}"),
        None => name.to_owned(),
    };
    let Ok(exe) = std::env::current_exe() else {
        panic!("{test}: no path to the test binary");
    };
    let spawned = std::process::Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
            "--",
        ])
        .arg(&exe)
        .args(["--exact", &test, "--nocapture", "--test-threads", "1"])
        .env(INNER, "1")
        .output();
    let out = match spawned {
        Ok(out) => out,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            skip(&test, "no unshare on PATH");
            return false;
        }
        Err(e) => panic!("{test}: cannot run unshare: {e}"),
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Only the kernel refusing the namespace or its id map is the host's
    // answer; any other launcher error (a bad option, a failed exec) fails.
    let refused = [
        "unshare failed",
        "/proc/self/uid_map",
        "/proc/self/setgroups",
    ];
    if !out.status.success()
        && stderr.starts_with("unshare: ")
        && refused.iter().any(|r| stderr.contains(r))
    {
        skip(&test, &format!("the host refused the namespace: {stderr}"));
        return false;
    }
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{test} in a user namespace: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
    // A body that skipped part of itself says so on its stderr, which only
    // this process can pass on.
    for line in stderr.lines().filter(|l| l.contains("skipped")) {
        eprintln!("{test}: {line}");
    }
    false
}

/// Set on a host that grants the namespace and casefold tmpfs, every skip
/// here fails instead, so a broken fixture cannot pass as an unsupported
/// host.
const STRICT: &str = "BROKKR_TEST_REQUIRE_USERNS";

/// Report a part of a fixture the host cannot run, or fail under
/// [`STRICT`].
pub(super) fn skip(test: &str, why: &str) {
    assert!(
        std::env::var_os(STRICT).is_none(),
        "{test}: {why}, and {STRICT} is set"
    );
    eprintln!("{test}: skipped, {why}");
}

fn c(path: &Path) -> CString {
    CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())).unwrap()
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Mount a fresh tmpfs at `at`, with `data` as its options.
pub(super) fn tmpfs(at: &Path, data: &str) -> io::Result<()> {
    let target = c(at);
    let data = CString::new(data).map_err(|_| io::Error::other("nul in mount data"))?;
    // SAFETY: NUL-terminated strings that outlive the call.
    check(unsafe {
        libc::mount(
            c"tmpfs".as_ptr(),
            target.as_ptr(),
            c"tmpfs".as_ptr(),
            0,
            data.as_ptr().cast(),
        )
    })
}

/// Bind `from` at `at`: the same filesystem, so the same device, under
/// another mount id.
pub(super) fn bind(from: &Path, at: &Path) -> io::Result<()> {
    let (source, target) = (c(from), c(at));
    // SAFETY: NUL-terminated strings that outlive the call.
    check(unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    })
}

pub(super) fn unmount(at: &Path) -> io::Result<()> {
    let target = c(at);
    // SAFETY: a NUL-terminated string that outlives the call.
    check(unsafe { libc::umount2(target.as_ptr(), 0) })
}

/// Mark the empty directory `dir` case-insensitive (`FS_CASEFOLD_FL`).
pub(super) fn casefold(dir: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd as _;
    const FS_CASEFOLD_FL: libc::c_uint = 0x4000_0000;
    let file = std::fs::File::open(dir)?;
    let mut flags: libc::c_uint = 0;
    // SAFETY: a valid descriptor and a flag word; the request numbers encode
    // a long, but the kernel reads and writes a 32-bit int.
    check(unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) })?;
    flags |= FS_CASEFOLD_FL;
    check(unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &raw const flags) })
}
