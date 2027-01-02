//! The process environment cargo expects to find.
//!
//! Cargo is normally started by rustup's proxy, which names the toolchain, and
//! is itself the program that build scripts and tests find in `CARGO`. Clippy
//! is a wrapper `cargo clippy` puts in the environment. The front end is none
//! of these, so it sets the same variables before cargo reads any.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail};
use brokkr_build_plan::{Operation, Request};
use cargo_util::paths::resolve_executable;

/// Set the variables for `request`. Only before any other thread exists.
pub fn prepare(request: &Request) -> anyhow::Result<()> {
    let sysroot = sysroot()?;
    set("CARGO", toolchain_cargo(&sysroot)?);
    if std::env::var_os("RUSTUP_TOOLCHAIN").is_none() && rustc_is_a_proxy() {
        // Without this the proxy picks a toolchain again for every compiler,
        // from the directory of the crate being compiled.
        set("RUSTUP_TOOLCHAIN", toolchain_name(&sysroot));
    }
    // The request's target directory holds everything (`domain::configure`).
    // SAFETY: no other thread exists yet.
    unsafe { std::env::remove_var("CARGO_BUILD_BUILD_DIR") };
    if let Operation::Clippy { args } = &request.operation {
        let driver = sysroot.join("bin/clippy-driver");
        if !driver.is_file() {
            bail!("the toolchain at {} has no clippy", sysroot.display());
        }
        set("RUSTC_WORKSPACE_WRAPPER", driver);
        // `cargo clippy` hands its driver the lint flags in this form.
        let args: String = args
            .iter()
            .map(|arg| format!("{arg}__CLIPPY_HACKERY__"))
            .collect();
        set("CLIPPY_ARGS", args);
    }
    Ok(())
}

fn set(name: &str, value: impl AsRef<OsStr>) {
    // SAFETY: `prepare` runs before any other thread exists.
    unsafe { std::env::set_var(name, value) };
}

// Always ask rustup to resolve overrides and pins again. Only a proxy
// linked to its sibling rustup can use an earlier sysroot answer.
fn selected_compiler() -> Option<(PathBuf, Option<PathBuf>)> {
    use std::io::Read as _;
    let rustc = resolve_executable(Path::new("rustc")).ok()?;
    let proxy = rustc.with_file_name("rustup");
    if !proxy.is_absolute() || rustc.canonicalize().ok()? != proxy {
        return None;
    }
    let mut magic = [0; 4];
    std::fs::File::open(&proxy)
        .ok()?
        .read_exact(&mut magic)
        .ok()?;
    if magic != *b"\x7fELF" {
        return None;
    }
    let which = Command::new(&proxy)
        .args(["which", "rustc"])
        .output()
        .ok()?;
    if !which.status.success() || !which.stderr.is_empty() {
        return None;
    }
    let compiler = OsString::from_vec(which.stdout.strip_suffix(b"\n")?.to_vec());
    Some((compiler.into(), Some(proxy)))
}

/// The directory of the toolchain that applies here, asked of `rustc` so that
/// rustup's overrides and pins decide it as they do for cargo.
fn sysroot() -> anyhow::Result<PathBuf> {
    let mut cmd = Command::new("rustc");
    cmd.args(["--print", "sysroot"]);
    let output = brokkr_lock::queries::probe(&mut cmd, selected_compiler)
        .unwrap_or_else(|| cmd.stderr(Stdio::inherit()).output())
        .context("cannot run rustc")?;
    if !output.stderr.is_empty() {
        use std::io::Write as _;
        std::io::stderr().write_all(&output.stderr)?;
    }
    if !output.status.success() {
        bail!("`rustc --print sysroot` failed: {}", output.status);
    }
    let mut path = output.stdout;
    if path.last() == Some(&b'\n') {
        path.pop();
    }
    Ok(PathBuf::from(OsString::from_vec(path)))
}

/// A linked toolchain can lack a cargo. The one the caller runs under, or the
/// one on `PATH`, is then what `cargo` would mean too.
fn toolchain_cargo(sysroot: &Path) -> anyhow::Result<PathBuf> {
    let own = sysroot.join("bin/cargo");
    if own.is_file() {
        return Ok(own);
    }
    if let Some(inherited) = std::env::var_os("CARGO").filter(|cargo| !cargo.is_empty()) {
        return Ok(inherited.into());
    }
    resolve_executable(Path::new("cargo")).context("cannot find cargo")
}

/// Whether `rustc` on `PATH` is rustup under another name, by a link of either
/// kind. The length test for hard links is the one cargo uses.
fn rustc_is_a_proxy() -> bool {
    let resolve = |name: &str| {
        let path = resolve_executable(Path::new(name)).ok()?;
        std::fs::canonicalize(path).ok()
    };
    let (Some(rustc), Some(rustup)) = (resolve("rustc"), resolve("rustup")) else {
        return false;
    };
    let length = |path: &Path| std::fs::metadata(path).map(|meta| meta.len()).ok();
    rustc == rustup || length(&rustc) == length(&rustup)
}

/// The toolchain's name as rustup spells it, or its path for one linked from
/// elsewhere, which rustup and cargo accept in its place.
fn toolchain_name(sysroot: &Path) -> OsString {
    let home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".rustup")));
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let installed = home.and_then(|home| canonical(&home.join("toolchains")));
    let toolchain = canonical(sysroot);
    match toolchain.as_deref().and_then(Path::file_name) {
        Some(name)
            if installed.is_some()
                && toolchain.as_deref().and_then(Path::parent) == installed.as_deref() =>
        {
            name.to_owned()
        }
        _ => sysroot.as_os_str().to_owned(),
    }
}
