//! Where a package comes from, parsed from Cargo's source strings.

use serde::Serialize;

/// Provenance of a resolved package. Cargo encodes both local cases as null,
/// so only the graph can distinguish a workspace member from a path dependency.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum PackageSource {
    CratesIo,
    Registry(String),
    Git(Box<GitSource>),
    Path,
    Member,
    Unknown(String),
}

impl PackageSource {
    pub(crate) fn parse(source: Option<&str>, member: bool) -> Self {
        if member {
            return Self::Member;
        }
        let Some(source) = source else {
            return Self::Path;
        };
        if matches!(
            source,
            "registry+https://github.com/rust-lang/crates.io-index"
                | "sparse+https://index.crates.io/"
        ) {
            return Self::CratesIo;
        }
        if let Some(body) = source.strip_prefix("git+")
            && let Some(git) = GitSource::parse(source, body)
        {
            return Self::Git(Box::new(git));
        }
        if let Some(url) = source
            .strip_prefix("registry+")
            .or_else(|| source.strip_prefix("sparse+"))
            .filter(|url| !url.is_empty())
        {
            return Self::Registry(url.to_owned());
        }
        Self::Unknown(source.to_owned())
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::CratesIo => "crates.io".into(),
            Self::Registry(url) => format!("registry={url}"),
            Self::Git(git) => git.raw.clone(),
            Self::Path => "path".into(),
            Self::Member => "workspace".into(),
            Self::Unknown(raw) => raw.clone(),
        }
    }
}

/// A requested Git ref, distinct from the commit Cargo resolved.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum GitRef {
    Branch(String),
    Tag(String),
    Rev(String),
    DefaultBranch,
}

/// The parsed fields of `git+URL[?branch=NAME|tag=NAME|rev=SHA]#SHA`.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GitSource {
    // Keep Cargo's spelling for the published focus source label.
    raw: String,
    pub(crate) url: String,
    pub(crate) requested_ref: GitRef,
    pub(crate) resolved_rev: Option<String>,
    pub(crate) requested_rev: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) tag: Option<String>,
}

impl GitSource {
    fn parse(raw: &str, body: &str) -> Option<Self> {
        let (url_and_query, fragment) = body
            .split_once('#')
            .map_or((body, None), |(url, fragment)| (url, Some(fragment)));
        let (url, query) = url_and_query.split_once('?').unwrap_or((url_and_query, ""));
        if url.is_empty() {
            return None;
        }

        let mut branch = None;
        let mut tag = None;
        let mut requested_rev = None;
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            if value.is_empty() {
                continue;
            }
            match key {
                "branch" => branch = Some(value.to_owned()),
                "tag" => tag = Some(value.to_owned()),
                "rev" => requested_rev = Some(value.to_owned()),
                _ => {}
            }
        }
        // Cargo emits one ref selector. Keep deps' precedence if metadata
        // supplies several, and keep their values in Cargo's URL spelling.
        let requested_ref = tag
            .clone()
            .map(GitRef::Tag)
            .or_else(|| branch.clone().map(GitRef::Branch))
            .or_else(|| requested_rev.clone().map(GitRef::Rev))
            .unwrap_or(GitRef::DefaultBranch);
        Some(Self {
            raw: raw.to_owned(),
            url: url.to_owned(),
            requested_ref,
            resolved_rev: fragment.filter(|sha| !sha.is_empty()).map(str::to_owned),
            requested_rev,
            branch,
            tag,
        })
    }
}
