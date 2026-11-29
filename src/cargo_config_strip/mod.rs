//! `strip_rustflags`: removing named flags from a tree's own
//! cargo config for the locked window.
//!
//! A foreign checkout's `.cargo/config.toml` can carry a flag that breaks on
//! this host (a `-fuse-ld=lld` with no lld installed, joined by cargo with the
//! user-wide linker choice). Cargo has no way to subtract an array element:
//! `--config` and the environment-variable spellings merge, and `RUSTFLAGS`
//! replaces every config source at once. So while brokkr holds the global
//! lock it puts a filtered copy of the one file cargo reads in `<tree>/.cargo`
//! in place, and restores the original before the lock is released. The rest
//! of the file - `-Dwarnings`, `build.warnings`, `rustdocflags` - keeps
//! applying, which is why this edits rather than moves the file aside.
//!
//! [`matching`] owns which elements are removed; [`transaction`] owns how the
//! file is replaced and recovered. Includes are not followed: only flags
//! physically present in the selected file are edited, and an entry that
//! matched nothing is warned about, naming any include and response file it
//! saw as places the flag might live instead.

mod directory;
pub mod matching;
pub mod transaction;

use std::path::{Path, PathBuf};

use crate::error::DevError;
use crate::output;

pub use matching::StripSpec;
pub use transaction::{Installed, has_leftovers, recover, take_over_and_recover};

/// The shared read-only Cargo selector, also used by rustflags discovery.
pub(crate) fn selected_config_file(cargo_dir: &Path) -> Option<PathBuf> {
    // This probe supplies optional source attribution. The locked edit below
    // uses the fallible transaction probe when it must act on the directory.
    let dir = directory::Directory::open(cargo_dir).ok()?;
    Some(cargo_dir.join(dir.selected_config()?))
}

/// Put the filtered copy of `dir`'s selected cargo config in place for the
/// locked window, or return `None` when no entry matches anything. The
/// caller has run [`recover`] on `dir` first.
pub fn activate(dir: &Path, specs: &[StripSpec]) -> Result<Option<Installed>, DevError> {
    if specs.is_empty() {
        return Ok(None);
    }
    let cargo_dir = dir.join(".cargo");
    let selected = transaction::open_dir(&cargo_dir)?
        .and_then(|dir| dir.selected_config().map(|base| (dir, base)));
    let Some((cargo_dir, base)) = selected else {
        output::warn(&format!(
            "strip_rustflags: {} has no cargo config, so nothing was stripped",
            crate::output::path(&cargo_dir)
        ));
        return Ok(None);
    };
    let names = transaction::Names::new(&cargo_dir.path, base);
    let file = output::path(&names.live).to_string();
    let text = transaction::read_config(&cargo_dir, &names.live)?;
    let mut scan = matching::filter_document(&text, specs, &file)?;
    if scan.text.is_none() {
        warn_unmatched(specs, &scan, &file);
        return Ok(None);
    }

    // No source-switch attribution here: which target table a host build
    // matches is the compiler chain's answer, and this runs while
    // acquisition holds the exclusive compile lease, where a configured
    // compiler or wrapper that enters the rustc guard as a compile would
    // wait on this process.
    let installed = transaction::install_selected(cargo_dir, names, |moved| {
        if moved != text.as_str() {
            scan = matching::filter_document(moved, specs, &file)?;
        }
        Ok(scan.text.take())
    })?;
    warn_unmatched(specs, &scan, &file);
    if installed.is_some() {
        let removed: usize = scan.counts.iter().sum();
        let noun = if removed == 1 { "match" } else { "matches" };
        // A successful state change belongs in the run log, with a console
        // fallback for locked commands that have no log. Only an unapplied
        // request is a warning. The line reports the file edit, which is true
        // whatever else Cargo reads: when `RUSTFLAGS` shadows config rustflags
        // the file's flags are not passed at all, and whether the environment
        // carries the same flag again is outside a file edit.
        output::detail_or_console(&format!(
            "cargo config: strip_rustflags removed {removed} {noun} from {file}"
        ));
    }
    Ok(installed)
}

fn warn_unmatched(specs: &[StripSpec], scan: &matching::DocumentEdit, file: &str) {
    for (spec, count) in specs.iter().zip(&scan.counts) {
        if *count == 0 {
            let mut hint = Vec::new();
            if scan.has_include {
                hint.push("the file has an `include`, which brokkr does not edit");
            }
            if scan.has_response_file {
                hint.push("a rustflags value holds an @response file, which brokkr does not read");
            }
            let hint = if hint.is_empty() {
                String::new()
            } else {
                format!(" ({})", hint.join("; "))
            };
            output::warn(&format!(
                "strip_rustflags {:?} matched nothing in {file}{hint}",
                spec.raw()
            ));
        }
    }
}
