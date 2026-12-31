//! What a command does to a checkout before it reads Cargo there. Drives the
//! real executable, since dispatch decides the order.

#![allow(clippy::unwrap_used, reason = "a broken fixture fails the test")]

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

brokkr_test_scratch::declare!(SCRATCH, root = ".");

/// A crate two levels below anything that could hold a `brokkr.toml`.
fn checkout(name: &str) -> (PathBuf, PathBuf) {
    let root = SCRATCH
        .dir("tree_policy_order", name)
        .canonicalize()
        .unwrap();
    let home = root.join("home");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home.join(".brokkr"))
        .unwrap();
    let checkout = root.join("outer/checkout");
    fs::create_dir_all(checkout.join(".cargo")).unwrap();
    fs::create_dir(checkout.join("src")).unwrap();
    fs::write(checkout.join("src/lib.rs"), "").unwrap();
    fs::write(
        checkout.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    (home, checkout)
}

fn brokkr(home: &Path, checkout: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brokkr"));
    command
        .args(args)
        .current_dir(checkout)
        .env("HOME", home)
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .stdin(Stdio::null());
    // rustup's default toolchain is the host's, not the fixture home's.
    if std::env::var_os("RUSTUP_HOME").is_none()
        && let Some(home) = std::env::home_dir()
    {
        command.env("RUSTUP_HOME", home.join(".rustup"));
    }
    // This test runs under a brokkr of its own, whose hold and lease the
    // fixture's brokkr must not take for an ancestor's.
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("BROKKR_") || text.starts_with("XDG_") {
            command.env_remove(&name);
        }
    }
    command
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The `brokkr.toml` that asked for the edit can be gone by the time the next
/// command finds what a killed one left.
#[test]
fn an_interrupted_edit_is_recovered_without_a_config() {
    let (home, checkout) = checkout("recovery");
    let config = checkout.join(".cargo/config.toml");
    let aside = checkout.join(".cargo/config.toml.brokkr-original");
    let text = "[build]\ntarget-dir = \"elsewhere\"\n";

    // Without the lock, unless there is something to recover.
    fs::write(&aside, text).unwrap();
    let ran = brokkr(&home, &checkout, &["deps", "--metadata"])
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    let stdout = String::from_utf8_lossy(&ran.stdout);
    let target = checkout.join("elsewhere");
    assert!(stdout.contains(target.to_str().unwrap()), "{stdout}");
    assert_eq!(fs::read_to_string(&config).unwrap(), text);
    assert!(!aside.exists());

    // Under it. The crate has nothing to run, which is found out by asking
    // Cargo.
    fs::rename(&config, &aside).unwrap();
    let ran = brokkr(&home, &checkout, &["run", "absent"])
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(1), "{}", stderr(&ran));
    assert_eq!(fs::read_to_string(&config).unwrap(), text);
    assert!(!aside.exists());
}

/// A fresh hold checks the rustc guards before any policy applies, when
/// rustup would still see a pin the policy hides.
#[test]
fn taking_the_lock_asks_rustup_nothing() {
    let (home, checkout) = checkout("rustup");
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let rustup = bin.join("rustup");
    let asked = home.join("asked");
    let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", asked.display());
    fs::write(&rustup, script).unwrap();
    fs::set_permissions(&rustup, fs::Permissions::from_mode(0o755)).unwrap();
    // One file under both names is how the proxy is recognised.
    fs::hard_link(&rustup, bin.join("cargo")).unwrap();

    let ran = brokkr(&home, &checkout, &["lock", "run", "--", "/bin/true"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", stderr(&ran));
    let asked = fs::read_to_string(&asked).unwrap_or_default();
    assert_eq!(asked, "");
}
