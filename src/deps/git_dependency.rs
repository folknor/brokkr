//! `git_dependency` phase.
//!
//! Reports Git packages using the source parsed by Cargo metadata.

use serde::Serialize;

use super::CargoMetadata;
use crate::cargo::metadata::{GitRef, PackageSource};

#[derive(Serialize)]
pub(super) struct GitDependencyEvent {
    #[serde(rename = "crate")]
    pub(super) krate: String,
    pub(super) version: String,
    /// Repo URL with the `git+` prefix stripped.
    pub(super) url: String,
    /// Ref requested by the manifest, or the default branch when no ref was
    /// specified.
    pub(super) requested_ref: GitRef,
    /// Resolved commit SHA from the source URL fragment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) resolved_rev: Option<String>,
    /// Compatibility field retained for existing NDJSON consumers. This has
    /// the old `rev` meaning: the resolved fragment, falling back to a
    /// requested `?rev=` when Cargo supplied no fragment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rev: Option<String>,
    /// Compatibility field retained for existing NDJSON consumers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) branch: Option<String>,
    /// Compatibility field retained for existing NDJSON consumers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tag: Option<String>,
}

pub fn run(metadata: &CargoMetadata) -> Vec<GitDependencyEvent> {
    let mut events = Vec::new();
    for pkg in &metadata.packages {
        let Some(PackageSource::Git(source)) = metadata.source(&pkg.id) else {
            continue;
        };
        events.push(GitDependencyEvent {
            krate: pkg.name.clone(),
            version: pkg.version.clone(),
            url: source.url.clone(),
            requested_ref: source.requested_ref.clone(),
            resolved_rev: source.resolved_rev.clone(),
            rev: source
                .resolved_rev
                .as_ref()
                .or(source.requested_rev.as_ref())
                .cloned(),
            branch: source.branch.clone(),
            tag: source.tag.clone(),
        });
    }
    events.sort_by(|a, b| a.krate.cmp(&b.krate).then(a.version.cmp(&b.version)));
    events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo::metadata::GitSource;

    fn parse_git_source(source: &str) -> Option<Box<GitSource>> {
        match PackageSource::parse(Some(source), false) {
            PackageSource::Git(git) => Some(git),
            _ => None,
        }
    }

    #[test]
    fn parses_rev_pin() {
        let p = parse_git_source("git+https://github.com/iced-rs/winit.git?rev=requested#resolved")
            .expect("parses");
        assert_eq!(p.url, "https://github.com/iced-rs/winit.git");
        assert!(matches!(&p.requested_ref, GitRef::Rev(rev) if rev == "requested"));
        assert_eq!(p.resolved_rev.as_deref(), Some("resolved"));
    }

    #[test]
    fn parses_branch() {
        let p = parse_git_source("git+https://github.com/foo/bar?branch=main#deadbeef")
            .expect("parses");
        assert_eq!(p.url, "https://github.com/foo/bar");
        assert!(matches!(&p.requested_ref, GitRef::Branch(branch) if branch == "main"));
        assert_eq!(p.resolved_rev.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn parses_tag() {
        let p = parse_git_source("git+https://github.com/foo/bar?tag=v1.0#abc").expect("parses");
        assert!(matches!(&p.requested_ref, GitRef::Tag(tag) if tag == "v1.0"));
        assert_eq!(p.resolved_rev.as_deref(), Some("abc"));
    }

    #[test]
    fn parses_default_branch() {
        let p = parse_git_source("git+https://github.com/foo/bar#abc").expect("parses");
        assert_eq!(p.url, "https://github.com/foo/bar");
        assert!(matches!(&p.requested_ref, GitRef::DefaultBranch));
        assert_eq!(p.resolved_rev.as_deref(), Some("abc"));
    }

    #[test]
    fn rejects_registry_source() {
        assert!(parse_git_source("registry+https://example.com").is_none());
    }
}
