//! Read shipped binary names from Cargo's manifest for the build script.

use std::io::{self, Read as _};

const COMPANIONS: [(&str, &str); 3] = [
    ("src/bin/rustc_guard/main.rs", "BROKKR_BIN_GUARD"),
    (
        "src/bin/results_server/main.rs",
        "BROKKR_BIN_RESULTS_SERVER",
    ),
    ("src/bin/fstrim_helper.rs", "BROKKR_BIN_FSTRIM"),
];

pub(super) fn emit() -> Result<(), String> {
    println!("cargo:rerun-if-changed=Cargo.toml");
    let contents = read_manifest().map_err(|error| format!("cannot read Cargo.toml: {error}"))?;
    let manifest: toml::Table =
        toml::from_str(&contents).map_err(|error| format!("cannot parse Cargo.toml: {error}"))?;
    let targets = manifest
        .get("bin")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "Cargo.toml has no [[bin]] targets".to_owned())?;

    for (path, variable) in COMPANIONS {
        let mut matching = targets
            .iter()
            .filter(|target| target.get("path").and_then(toml::Value::as_str) == Some(path));
        let name = matching
            .next()
            .and_then(|target| target.get("name"))
            .and_then(toml::Value::as_str)
            .ok_or_else(|| format!("Cargo.toml must name the companion bin at {path}"))?;
        if matching.next().is_some() {
            return Err(format!("Cargo.toml has multiple bin targets at {path}"));
        }
        println!("cargo::rustc-env={variable}={name}");
    }
    Ok(())
}

pub(super) fn read_manifest() -> io::Result<String> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open("Cargo.toml")?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular manifest file",
        ));
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    Ok(contents)
}
