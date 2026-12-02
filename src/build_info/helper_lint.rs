//! The lint flags for the build script's Clippy pass over the launch helper.
//!
//! The helper (`src/launch/helper_main.rs`) is compiled by the build script,
//! not by Cargo, so `cargo clippy` never sees it as a crate. Under `cargo
//! clippy` the build script runs one extra metadata-only compile of it through
//! the `clippy-driver` Cargo hands build scripts as `RUSTC_WORKSPACE_WRAPPER`,
//! with these flags: the manifest's Clippy lints first (its own or, through
//! `[lints] workspace = true`, `[workspace.lints.clippy]`), as Cargo
//! renders it for every other unit, then the lint-level controls the caller
//! passed after `--`.
//!
//! Only lint-level controls are taken from `CLIPPY_ARGS`, never the whole
//! channel: it is a compiler argument channel, and a forwarded `-C panic`,
//! `--cfg` or `--error-format` would check a helper other than the one that
//! ships (`-C panic=unwind` does not even compile without std). The child gets
//! no `CLIPPY_ARGS` of its own, so `--no-deps` cannot turn its linting off;
//! brokkr is never a dependency, so its build script runs only when it is the
//! package being linted. An explicit `--cap-lints=allow` does turn Clippy off
//! there, as it does for any crate.
//!
//! Shared by path with the build script; brokkr compiles it only for tests.

/// Clippy's separator between the arguments it packs into `CLIPPY_ARGS`.
pub(crate) const CLIPPY_ARGS_SEPARATOR: &str = "__CLIPPY_HACKERY__";

/// Whether a workspace wrapper is Clippy's driver, judged by file stem.
pub(crate) fn is_clippy_driver(wrapper: &std::path::Path) -> bool {
    wrapper
        .file_stem()
        .is_some_and(|stem| stem == "clippy-driver")
}

/// The manifest's Clippy lints as rustc flags, in Cargo's order: ascending
/// priority, then name. A value is a level string or a table with `level` and
/// an optional `priority`.
///
/// `[lints] workspace = true` inherits `[workspace.lints.clippy]`. The package
/// is its own workspace root, so the table is read from the same manifest; an
/// inheriting manifest without `[workspace.lints]` is refused rather than
/// linting the helper with no policy at all.
pub(crate) fn manifest_lint_flags(manifest: &toml::Table) -> Result<Vec<String>, String> {
    let Some(lints) = manifest.get("lints") else {
        return Ok(Vec::new());
    };
    let (table, origin) = if lints.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
        let inherited = manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("lints"))
            .ok_or_else(|| {
                "Cargo.toml inherits workspace lints but has no [workspace.lints]".to_owned()
            })?;
        (inherited.get("clippy"), "[workspace.lints.clippy]")
    } else {
        (lints.get("clippy"), "[lints.clippy]")
    };
    let Some(table) = table else {
        return Ok(Vec::new());
    };
    let table = table
        .as_table()
        .ok_or_else(|| format!("Cargo.toml {origin} is not a table"))?;
    let mut entries = Vec::with_capacity(table.len());
    for (name, value) in table {
        let (level, priority) = match value {
            toml::Value::String(level) => (level.as_str(), 0),
            toml::Value::Table(spec) => (
                spec.get("level")
                    .and_then(toml::Value::as_str)
                    .ok_or_else(|| format!("Cargo.toml lint clippy::{name} has no level"))?,
                spec.get("priority")
                    .and_then(toml::Value::as_integer)
                    .unwrap_or(0),
            ),
            _ => return Err(format!("Cargo.toml lint clippy::{name} has no level")),
        };
        let flag = match level {
            "forbid" => "-F",
            "deny" => "-D",
            "warn" => "-W",
            "allow" => "-A",
            other => {
                return Err(format!(
                    "Cargo.toml lint clippy::{name} has level {other:?}"
                ));
            }
        };
        entries.push((priority, name.as_str(), flag));
    }
    entries.sort_unstable();
    Ok(entries
        .into_iter()
        .flat_map(|(_, name, flag)| [flag.to_owned(), format!("clippy::{name}")])
        .collect())
}

/// The lint-level controls in a `CLIPPY_ARGS` value, in order: the short
/// level flags attached or separate, the long ones with `=` or separate, and
/// `--cap-lints` either way. Everything else is dropped.
pub(crate) fn lint_controls(clippy_args: &str) -> Vec<String> {
    const SEPARATE: [&str; 10] = [
        "-A",
        "-W",
        "-D",
        "-F",
        "--allow",
        "--warn",
        "--deny",
        "--forbid",
        "--force-warn",
        "--cap-lints",
    ];
    const ATTACHED: [&str; 10] = [
        "-A",
        "-W",
        "-D",
        "-F",
        "--allow=",
        "--warn=",
        "--deny=",
        "--forbid=",
        "--force-warn=",
        "--cap-lints=",
    ];
    let mut out = Vec::new();
    let mut args = clippy_args
        .split(CLIPPY_ARGS_SEPARATOR)
        .filter(|arg| !arg.is_empty());
    while let Some(arg) = args.next() {
        if SEPARATE.contains(&arg) {
            if let Some(value) = args.next() {
                out.extend([arg.to_owned(), value.to_owned()]);
            }
        } else if ATTACHED.iter().any(|prefix| arg.starts_with(prefix)) {
            out.push(arg.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{CLIPPY_ARGS_SEPARATOR, is_clippy_driver, lint_controls, manifest_lint_flags};

    #[test]
    fn manifest_lints_render_in_cargo_order() {
        let manifest: toml::Table = toml::from_str(
            "[lints.clippy]\n\
             zeta = \"deny\"\n\
             alpha = \"warn\"\n\
             pedantic = { level = \"allow\", priority = -1 }\n",
        )
        .unwrap();
        assert_eq!(
            manifest_lint_flags(&manifest).unwrap(),
            [
                "-A",
                "clippy::pedantic",
                "-W",
                "clippy::alpha",
                "-D",
                "clippy::zeta"
            ]
        );
        let bad: toml::Table = toml::from_str("[lints.clippy]\nx = \"loud\"\n").unwrap();
        assert!(manifest_lint_flags(&bad).is_err());
        assert!(manifest_lint_flags(&toml::Table::new()).unwrap().is_empty());
    }

    #[test]
    fn inherited_lints_render_like_the_package_table() {
        let own: toml::Table = toml::from_str(
            "[lints.clippy]\n\
             zeta = \"deny\"\n\
             pedantic = { level = \"allow\", priority = -1 }\n",
        )
        .unwrap();
        let inherited: toml::Table = toml::from_str(
            "[workspace.lints.clippy]\n\
             zeta = \"deny\"\n\
             pedantic = { level = \"allow\", priority = -1 }\n\
             [lints]\n\
             workspace = true\n",
        )
        .unwrap();
        assert_eq!(
            manifest_lint_flags(&inherited).unwrap(),
            manifest_lint_flags(&own).unwrap()
        );
        let orphan: toml::Table = toml::from_str("[lints]\nworkspace = true\n").unwrap();
        assert!(manifest_lint_flags(&orphan).is_err());
    }

    #[test]
    fn only_lint_controls_are_taken_from_clippy_args() {
        let args = [
            "--cap-lints=warn",
            "-A",
            "clippy::a",
            "-Wclippy::b",
            "--deny",
            "clippy::c",
            "--forbid=clippy::d",
            "-Cpanic=unwind",
            "--cfg",
            "x",
            "--error-format=json",
            "--no-deps",
            "--cap-lints",
            "allow",
        ]
        .join(CLIPPY_ARGS_SEPARATOR);
        assert_eq!(
            lint_controls(&format!("{args}{CLIPPY_ARGS_SEPARATOR}")),
            [
                "--cap-lints=warn",
                "-A",
                "clippy::a",
                "-Wclippy::b",
                "--deny",
                "clippy::c",
                "--forbid=clippy::d",
                "--cap-lints",
                "allow"
            ]
        );
        assert!(lint_controls("").is_empty());
    }

    #[test]
    fn the_driver_is_known_by_its_stem() {
        assert!(is_clippy_driver("/x/bin/clippy-driver".as_ref()));
        assert!(!is_clippy_driver("/x/bin/sccache".as_ref()));
    }
}
