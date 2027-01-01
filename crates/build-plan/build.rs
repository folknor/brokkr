//! Give both halves the same name for the wire contract and planner.
//! Hash relative names and lengths too, so neither relocation nor traversal
//! order matters and file boundaries are unambiguous.

use std::{fs, io, path::Path};

fn hash(path: &Path, digest: &mut blake3::Hasher) -> io::Result<()> {
    if path.is_dir() {
        let mut entries = fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        for entry in entries {
            hash(&entry, digest)?;
        }
    } else {
        let contents = fs::read(path)?;
        digest.update(path.as_os_str().as_encoded_bytes());
        digest.update(&[0]);
        digest.update(&contents.len().to_le_bytes());
        digest.update(&contents);
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut digest = blake3::Hasher::new();
    for input in [
        "Cargo.toml",
        "build.rs",
        "src",
        "../../cargo-front/src",
        "../../cargo-front/Cargo.toml",
        "../../.cargo/config.toml",
    ] {
        println!("cargo:rerun-if-changed={input}");
        hash(Path::new(input), &mut digest)?;
    }
    println!(
        "cargo:rustc-env=CARGO_FRONT_COMPATIBILITY_ID={}",
        digest.finalize()
    );
    Ok(())
}
