//! Workspace-relative path selectors over Cargo workspace members: the
//! `[[dependency_rule]]` `from_paths` and `[bin] install_paths` keys.
//!
//! A selector is a glob over each member's package directory (its manifest's
//! parent) relative to cargo metadata's `workspace_root`, so it means the same
//! wherever `brokkr.toml` sits and whichever checkout runs it. The root
//! package's directory is `.`. A member outside the workspace root has no
//! relative path and no selector reaches it. Globs compile as every brokkr
//! path glob does (`crate::globs`): `*` stays inside one component, so
//! `crates/*` is one level and `crates/**` recursive.
//!
//! The resolver reports what each glob matched and leaves every verdict to
//! its caller: a dependency rule turns the matches into a scope, install into
//! an ordered plan of bin-carrying packages.

use std::path::{Path, PathBuf};

use crate::cargo::metadata::{CargoMetadata, CargoPackage};
use crate::error::DevError;

/// Compile each glob alone, so a load-time typo fails with its own field
/// and spelling.
pub(crate) fn validate(globs: &[String], field: &str) -> Result<(), DevError> {
    for glob in globs {
        if glob.trim().is_empty() {
            return Err(DevError::Config(format!(
                "{field} has a blank entry - list workspace-relative package directories."
            )));
        }
        crate::globs::build_set(std::slice::from_ref(glob), field)?;
    }
    Ok(())
}

/// One glob and the workspace members it selects, ordered by package
/// directory.
pub(crate) struct GlobMatch<'a> {
    pub(crate) glob: &'a str,
    pub(crate) members: Vec<&'a CargoPackage>,
}

/// Every glob's matches over the workspace members of one snapshot.
pub(crate) fn match_members<'a>(
    metadata: &'a CargoMetadata,
    globs: &'a [String],
    field: &str,
) -> Result<Vec<GlobMatch<'a>>, DevError> {
    let mut members: Vec<(PathBuf, &CargoPackage)> = metadata
        .packages
        .iter()
        .filter(|pkg| metadata.is_member(&pkg.id))
        .filter_map(|pkg| Some((relative_dir(&metadata.workspace_root, pkg)?, pkg)))
        .collect();
    members.sort_by(|a, b| a.0.cmp(&b.0));
    globs
        .iter()
        .map(|glob| {
            let set = crate::globs::build_set(std::slice::from_ref(glob), field)?;
            Ok(GlobMatch {
                glob,
                members: members
                    .iter()
                    .filter(|(rel, _)| set.is_match(rel))
                    .map(|(_, pkg)| *pkg)
                    .collect(),
            })
        })
        .collect()
}

/// The member's package directory relative to the workspace root, `.` for
/// the root itself, `None` outside it.
pub(crate) fn relative_dir(workspace_root: &str, pkg: &CargoPackage) -> Option<PathBuf> {
    let dir = Path::new(&pkg.manifest_path).parent()?;
    let rel = dir.strip_prefix(workspace_root).ok()?;
    Some(if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel.to_owned()
    })
}

/// The refusal for a glob that selects no workspace member.
pub(crate) fn dead_glob(field: &str, glob: &str) -> String {
    format!(
        "{field} entry {glob:?} matches no workspace member's package directory \
         (relative to the cargo workspace root)"
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    pub(crate) fn metadata() -> CargoMetadata {
        serde_json::from_str(
            r#"{
  "workspace_root": "/repo",
  "packages": [
    {"name": "root", "id": "root", "manifest_path": "/repo/Cargo.toml", "dependencies": []},
    {"name": "core", "id": "core", "manifest_path": "/repo/crates/core/Cargo.toml", "dependencies": []},
    {"name": "deep", "id": "deep", "manifest_path": "/repo/crates/nested/deep/Cargo.toml", "dependencies": []},
    {"name": "cli", "id": "cli", "manifest_path": "/repo/bins/cli/Cargo.toml", "dependencies": []},
    {"name": "outside", "id": "outside", "manifest_path": "/elsewhere/Cargo.toml", "dependencies": []}
  ],
  "workspace_members": ["root", "core", "deep", "cli", "outside"]
}"#,
        )
        .unwrap()
    }

    fn names<'a>(matched: &GlobMatch<'a>) -> Vec<&'a str> {
        matched.members.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn globs_match_package_directories_relative_to_the_workspace_root() {
        let meta = metadata();
        let globs = ["crates/*", "crates/**", ".", "**", "nope/*"].map(str::to_owned);
        let matched = match_members(&meta, &globs, "f").unwrap();
        assert_eq!(names(&matched[0]), ["core"]);
        assert_eq!(names(&matched[1]), ["core", "deep"]);
        assert_eq!(names(&matched[2]), ["root"]);
        // `**` reaches every member with a relative path, never `outside`.
        assert_eq!(names(&matched[3]), ["root", "cli", "core", "deep"]);
        assert!(matched[4].members.is_empty());
    }

    #[test]
    fn validate_refuses_blank_and_malformed_globs() {
        assert!(validate(&["crates/*".into()], "f").is_ok());
        assert!(validate(&[" ".into()], "f").is_err());
        assert!(validate(&["crates/[".into()], "f").is_err());
    }
}
