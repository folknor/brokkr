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

use crate::output::ConsoleSession;
pub(crate) mod directory;
pub mod matching;
pub mod transaction;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::DevError;
use crate::output;

pub(crate) use directory::Directory;
pub use matching::StripSpec;
pub(crate) use transaction::Refresh;
pub use transaction::{Installed, has_leftovers};
pub(crate) use transaction::{open_dir, recover_at, recover_fenced};

/// The shared read-only Cargo selector, also used by rustflags discovery.
pub(crate) fn selected_config_file(cargo_dir: &Path) -> Option<PathBuf> {
    // This probe supplies optional source attribution. The locked edit below
    // uses the fallible transaction probe when it must act on the directory.
    let dir = directory::Directory::open(cargo_dir).ok()?;
    Some(cargo_dir.join(dir.selected_config()?))
}

/// Put the filtered copy of the selected cargo config in `cargo_dir`, the
/// `.cargo` directory the tree policy reserved, in place for the locked
/// window, or return `None` when no entry matches anything. `None` for the
/// directory means the checkout had no `.cargo` when it was reserved. The
/// caller has run [`recover_at`] on the same directory first.
pub(crate) fn activate(
    console: &ConsoleSession,
    checkout: &Path,
    cargo_dir: Option<&Arc<Directory>>,
    specs: &[StripSpec],
) -> Result<Option<Installed>, DevError> {
    if specs.is_empty() {
        return Ok(None);
    }
    let selected =
        cargo_dir.and_then(|dir| dir.selected_config().map(|base| (Arc::clone(dir), base)));
    let Some((cargo_dir, base)) = selected else {
        console.warn(&format!(
            "strip_rustflags: {} has no cargo config, so nothing was stripped",
            crate::output::path(&checkout.join(".cargo"))
        ));
        return Ok(None);
    };
    let names = transaction::Names::new(&cargo_dir.path, base);
    let file = output::path(&names.live).to_string();
    // A repair cut short leaves a file no filter can read, and only a locked
    // command can undo it. A stale journal beside a config that filters is
    // left for the fixer to report.
    let mended = transaction::mend_live(&cargo_dir, &names.live);
    let read = transaction::read_config(&cargo_dir, &names.live).and_then(|text| {
        let scan = matching::filter_document(&text, specs, &file)?;
        Ok((text, scan))
    });
    let (text, mut scan) = read.map_err(|error| mended.err().unwrap_or(error))?;
    if scan.text.is_none() {
        warn_unmatched(console, specs, &scan, &file);
        return Ok(None);
    }

    // No source-switch attribution here: which target table a host build
    // matches is the compiler chain's answer, and for a conditional hold
    // (fmt, env, install --names) this runs while acquisition holds the
    // exclusive compile lease. A configured compiler or wrapper that enters
    // the rustc guard as a compile would wait on this process there. Other
    // commands get here once the hold is live.
    let installed = transaction::install_selected(console, cargo_dir, names, |moved| {
        if moved != text.as_str() {
            scan = matching::filter_document(moved, specs, &file)?;
        }
        Ok(scan.text.take())
    })?;
    warn_unmatched(console, specs, &scan, &file);
    if installed.is_some() {
        let removed: usize = scan.counts.iter().sum();
        let noun = if removed == 1 { "match" } else { "matches" };
        // A successful state change belongs in the run log, with a console
        // fallback for locked commands that have no log. Only an unapplied
        // request is a warning. The line reports the file edit, which is true
        // whatever else Cargo reads: when `RUSTFLAGS` shadows config rustflags
        // the file's flags are not passed at all, and whether the environment
        // carries the same flag again is outside a file edit.
        console.detail_or_console(&format!(
            "cargo config: strip_rustflags removed {removed} {noun} from {file}"
        ));
    }
    Ok(installed)
}

/// Plan the copies to replace before a repair rewrites the file with this
/// identity from `before` to `after`. Empty when the file is not a config of
/// the reserved `cargo_dir`, or when it is and no copy of it is installed.
/// `installed` is the name this hold installed one at. It keeps its filter
/// even if Cargo would now select the other name.
pub(crate) fn plan_repair(
    cargo_dir: &Arc<Directory>,
    specs: &[StripSpec],
    installed: Option<&'static str>,
    file: (u64, u64),
    before: &[u8],
    after: &str,
) -> Result<Vec<Refresh>, DevError> {
    let filtered = installed
        .or_else(|| cargo_dir.selected_config())
        .filter(|_| !specs.is_empty());
    let mut plans = Vec::new();
    for base in transaction::BASES {
        let names = transaction::Names::new(&cargo_dir.path, base);
        let label = output::path(&names.live).to_string();
        let filter = (filtered == Some(base))
            .then_some(|text: &str| Ok(matching::filter_document(text, specs, &label)?.text));
        plans.extend(transaction::plan_refresh(
            cargo_dir,
            names,
            installed == Some(base),
            file,
            before,
            after,
            filter,
        )?);
    }
    Ok(plans)
}

fn warn_unmatched(
    console: &ConsoleSession,
    specs: &[StripSpec],
    scan: &matching::DocumentEdit,
    file: &str,
) {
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
            console.warn(&format!(
                "strip_rustflags {:?} matched nothing in {file}{hint}",
                spec.raw()
            ));
        }
    }
}
