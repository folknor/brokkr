//! Cargo's package selection: how a request spells it, and which workspace
//! members it reaches.
//!
//! A `-p` or `--exclude` operand is a small language, not a package name.
//! Cargo reads it as a package ID spec first (`foo`, `foo@1.2`,
//! `path+file:///w/foo#1.2.3`), and as a glob over member names only when it
//! is no spec and holds a glob character. The configured `packages`,
//! `test_exclude_packages` and `build_packages`, and the command line's `-p`,
//! all hold such operands.
//!
//! So a question about members is never answered by comparing an operand with
//! a member's name. It goes to [`WorkspaceMembers`], the reading of one
//! metadata snapshot. Planning a sweep turns its operands into member names
//! once ([`WorkspaceMembers::expand`]), and a selection does the same with the
//! command line's, so what comes after compares names. A run that plans again
//! reads the workspace again.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Component, Path, PathBuf};

use semver::{BuildMetadata, Op, Prerelease, Version, VersionReq};

use super::metadata::{CargoMetadata, CargoPackage, PackageId};

/// Cargo's package set, without lane eligibility or invocation provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PackageSelection {
    /// `-p` once per operand.
    Packages(Vec<String>),
    /// `--workspace`, less the members the operands select.
    WorkspaceExcluding(Vec<String>),
    /// No package flags: cargo's default members.
    Bare,
}

impl PackageSelection {
    /// The operands of a positive selection; `None` for the other two.
    pub(crate) fn packages(&self) -> Option<&[String]> {
        match self {
            Self::Packages(p) => Some(p),
            Self::WorkspaceExcluding(_) | Self::Bare => None,
        }
    }
}

/// The package flags of one selection, operands as written.
pub(crate) fn package_args(selection: &PackageSelection) -> Vec<String> {
    match selection {
        PackageSelection::Packages(p) => p
            .iter()
            .flat_map(|p| ["-p".to_owned(), p.clone()])
            .collect(),
        PackageSelection::WorkspaceExcluding(excluded) => {
            let mut args = vec!["--workspace".to_owned()];
            for p in excluded {
                args.extend(["--exclude".to_owned(), p.clone()]);
            }
            args
        }
        PackageSelection::Bare => Vec::new(),
    }
}

/// Whether an operand is a bare package name. It then selects the member of
/// that name and no other, so two of them compare as strings and no metadata
/// is needed.
pub(crate) fn is_plain_name(operand: &str) -> bool {
    matches!(
        Operand::parse(operand),
        Operand::Spec(Spec {
            version: None,
            source: Source::Any,
            ..
        })
    )
}

/// Whether cargo reads an operand as a glob, which can select several members.
/// A malformed one counts: cargo tries it as a glob and refuses it.
pub(crate) fn is_glob(operand: &str) -> bool {
    has_glob_character(operand) && Spec::parse(operand).is_none()
}

/// One operand, read as cargo reads it.
enum Operand {
    Spec(Spec),
    /// Matched against member names by the `glob` crate, as cargo does.
    /// `globset` gives `{`, `\` and `[^` meanings that cargo's globs lack.
    Glob(glob::Pattern),
    /// Cargo refuses it, so it selects nothing.
    Unreadable,
}

impl Operand {
    fn parse(operand: &str) -> Self {
        if let Some(spec) = Spec::parse(operand) {
            return Self::Spec(spec);
        }
        if !has_glob_character(operand) {
            return Self::Unreadable;
        }
        glob::Pattern::new(operand).map_or(Self::Unreadable, Self::Glob)
    }

    fn selects(&self, member: &Member) -> bool {
        match self {
            Self::Spec(spec) => spec.selects(member),
            Self::Glob(pattern) => pattern.matches(&member.name),
            Self::Unreadable => false,
        }
    }
}

/// The characters that make cargo try an operand as a glob.
fn has_glob_character(text: &str) -> bool {
    text.contains(['*', '?', '[', ']'])
}

/// A package ID spec: a name, and whatever else it pins.
struct Spec {
    name: String,
    version: Option<PartialVersion>,
    source: Source,
}

/// What a spec says of its package's source. A workspace member always comes
/// from a path, so every other source rules members out.
enum Source {
    Any,
    Path(PathBuf),
    Elsewhere,
}

impl Spec {
    /// `None` where cargo would not accept the text as a spec. A name is only
    /// checked for what tells a spec from a glob: any other bad name equals
    /// no member's.
    fn parse(text: &str) -> Option<Self> {
        let spec = if text.contains("://") {
            Self::from_url(text)?
        } else {
            let (name, version) = split_version(text)?;
            Self {
                name: name.to_owned(),
                version,
                source: Source::Any,
            }
        };
        (!spec.name.is_empty() && !has_glob_character(&spec.name)).then_some(spec)
    }

    /// `[KIND+]SCHEME://PATH[#NAME][@VERSION]`, where the path's last segment
    /// is the name of a fragment that has none.
    fn from_url(text: &str) -> Option<Self> {
        let (url, fragment) = match text.split_once('#') {
            Some((url, fragment)) => (url, Some(fragment)),
            None => (text, None),
        };
        let (scheme, rest) = url.split_once("://")?;
        let (path, query) = match rest.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (rest, None),
        };
        let source = if matches!(scheme, "file" | "path+file") {
            if query.is_some() {
                return None;
            }
            // A `file` URL's own host is empty or spelled out.
            match path.strip_prefix("localhost").unwrap_or(path) {
                local if local.starts_with('/') => Source::Path(directory(local)),
                _ => Source::Elsewhere,
            }
        } else {
            Source::Elsewhere
        };
        let last_segment = path.rsplit('/').next().unwrap_or(path);
        let (name, version) = match fragment {
            None => (last_segment, None),
            Some(fragment) => match split_version(fragment)? {
                (name, None) if !name.starts_with(char::is_alphabetic) => {
                    (last_segment, Some(PartialVersion::parse(name)?))
                }
                named => named,
            },
        };
        Some(Self {
            name: name.to_owned(),
            version,
            source,
        })
    }

    fn selects(&self, member: &Member) -> bool {
        self.name == member.name
            && self.version.as_ref().is_none_or(|wanted| {
                member
                    .version
                    .as_ref()
                    .is_some_and(|version| wanted.matches(version))
            })
            && match &self.source {
                Source::Any => true,
                Source::Path(dir) => member.dir.as_ref() == Some(dir),
                Source::Elsewhere => false,
            }
    }
}

/// `NAME@VERSION`, or the older `NAME:VERSION`, whose colon is not one of a
/// `::` in the name. `None` when what follows is no version.
fn split_version(text: &str) -> Option<(&str, Option<PartialVersion>)> {
    let split = text.rsplit_once('@').or_else(|| {
        text.rsplit_once(':')
            .filter(|(name, _)| !name.ends_with(':'))
    });
    match split {
        None => Some((text, None)),
        Some((name, version)) => Some((name, Some(PartialVersion::parse(version)?))),
    }
}

/// The directory a `file` URL's path names: percent escapes decoded, `.` and
/// `..` resolved as text, as URL parsing does.
fn directory(path: &str) -> PathBuf {
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(path).collect();
    let mut out = PathBuf::new();
    for component in Path::new(&OsString::from_vec(bytes)).components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// A version a spec pins, as far as it pins it: `1`, `1.2` or `1.2.3-rc.1`.
struct PartialVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Prerelease,
    build: BuildMetadata,
}

impl PartialVersion {
    fn parse(text: &str) -> Option<Self> {
        if let Ok(version) = Version::parse(text) {
            return Some(Self {
                major: version.major,
                minor: Some(version.minor),
                patch: Some(version.patch),
                pre: version.pre,
                build: version.build,
            });
        }
        // A requirement of one bare comparator is a version with parts left
        // off. Every other requirement cargo refuses here.
        if text.starts_with('^') {
            return None;
        }
        let requirement = VersionReq::parse(text).ok()?;
        let [comparator] = requirement.comparators.as_slice() else {
            return None;
        };
        (comparator.op == Op::Caret).then(|| Self {
            major: comparator.major,
            minor: comparator.minor,
            patch: comparator.patch,
            pre: comparator.pre.clone(),
            build: BuildMetadata::EMPTY,
        })
    }

    /// A part left off matches anything, except that a prerelease has to be
    /// asked for.
    fn matches(&self, version: &Version) -> bool {
        self.major == version.major
            && self.minor.is_none_or(|minor| minor == version.minor)
            && self.patch.is_none_or(|patch| patch == version.patch)
            && self.pre == version.pre
            && (self.build.is_empty() || self.build == version.build)
    }
}

/// One workspace member, as far as an operand can tell it from another.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub(crate) name: String,
    /// Cargo's own spec for exactly this package, whatever else the graph
    /// holds under its name.
    pub(crate) id: PackageId,
    version: Option<Version>,
    dir: Option<PathBuf>,
    default: bool,
}

/// The members of one metadata snapshot, in its order: the one place that
/// says which of them a package operand selects.
///
/// Cargo refuses two members of one name, so a name identifies a member.
#[derive(Debug, Clone, Default)]
pub(crate) struct WorkspaceMembers(Vec<Member>);

impl WorkspaceMembers {
    pub(crate) fn of(metadata: &CargoMetadata) -> Self {
        // An older cargo omits the default set. The whole workspace is then
        // the wide reading: it can only add an obligation.
        let default = metadata
            .workspace_default_members
            .as_ref()
            .unwrap_or(&metadata.workspace_members);
        Self(
            metadata
                .workspace_members
                .iter()
                .filter_map(|id| metadata.package(id))
                .map(|package| Member {
                    name: package.name.clone(),
                    id: package.id.clone(),
                    version: Version::parse(&package.version).ok(),
                    dir: Path::new(&package.manifest_path)
                        .parent()
                        .map(Path::to_path_buf),
                    default: default.contains(&package.id),
                })
                .collect(),
        )
    }

    /// Default members at version 0.1.0, each at `/ws/NAME`.
    #[cfg(test)]
    pub(crate) fn named(names: &[&str]) -> Self {
        Self(
            names
                .iter()
                .map(|name| Member {
                    name: (*name).to_owned(),
                    id: PackageId::from(format!("path+file:///ws/{name}#0.1.0")),
                    version: Some(Version::new(0, 1, 0)),
                    dir: Some(PathBuf::from(format!("/ws/{name}"))),
                    default: true,
                })
                .collect(),
        )
    }

    /// The members one operand selects: none when cargo would refuse it, or
    /// when it names a package outside the workspace.
    pub(crate) fn matching(&self, operand: &str) -> Vec<&Member> {
        let operand = Operand::parse(operand);
        self.0.iter().filter(|m| operand.selects(m)).collect()
    }

    /// The members any of `operands` selects, each once, in operand order,
    /// and the operands that select none.
    pub(crate) fn matching_any<'a>(&'a self, operands: &'a [String]) -> Selected<'a> {
        let mut out = Selected::default();
        for operand in operands {
            let matched = self.matching(operand);
            if matched.is_empty() {
                out.unmatched.push(operand);
            }
            for member in matched {
                if !out.contains(&member.name) {
                    out.members.push(member);
                }
            }
        }
        out
    }

    /// `operands` as the names of the members they select, each once and in
    /// operand order. One that selects none stays as written, for whoever has
    /// to refuse or report it.
    pub(crate) fn expand(&self, operands: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for operand in operands {
            let mut names: Vec<String> = self
                .matching(operand)
                .into_iter()
                .map(|member| member.name.clone())
                .collect();
            if names.is_empty() {
                names.push(operand.clone());
            }
            for name in names {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        out
    }

    /// The members a selection reaches. An exclusion that matches no member
    /// removes none, as cargo only warns about it.
    pub(crate) fn selected<'a>(&'a self, selection: &'a PackageSelection) -> Selected<'a> {
        let only = |keep: &dyn Fn(&Member) -> bool| Selected {
            members: self.0.iter().filter(|m| keep(m)).collect(),
            unmatched: Vec::new(),
        };
        match selection {
            PackageSelection::Packages(operands) => self.matching_any(operands),
            PackageSelection::WorkspaceExcluding(operands) => {
                let excluded = self.matching_any(operands);
                only(&|m| !excluded.contains(&m.name))
            }
            PackageSelection::Bare => only(&|m| m.default),
        }
    }
}

/// What a selection reaches in one workspace.
#[derive(Debug, Default)]
pub(crate) struct Selected<'a> {
    pub(crate) members: Vec<&'a Member>,
    /// Positive operands that select no member. What cargo makes of one is
    /// unknown here, so a reader must not take the members for the whole
    /// selection.
    pub(crate) unmatched: Vec<&'a str>,
}

impl<'a> Selected<'a> {
    pub(crate) fn contains(&self, name: &str) -> bool {
        self.members.iter().any(|m| m.name == name)
    }

    pub(crate) fn names(&self) -> Vec<&'a str> {
        self.members.iter().map(|m| m.name.as_str()).collect()
    }

    /// The selected members' packages in the snapshot they were read from.
    pub(crate) fn packages<'m>(&self, metadata: &'m CargoMetadata) -> Vec<&'m CargoPackage> {
        self.members
            .iter()
            .filter_map(|m| metadata.package(&m.id))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    /// `(name, version, directory)` members, `foo` the only default one.
    fn workspace(members: &[(&str, &str, &str)]) -> WorkspaceMembers {
        let packages: Vec<_> = members
            .iter()
            .map(|(name, version, dir)| {
                serde_json::json!({
                    "name": name, "version": version, "id": format!("{name}-id"),
                    "manifest_path": format!("{dir}/Cargo.toml"),
                })
            })
            .collect();
        let ids: Vec<_> = members.iter().map(|(n, ..)| format!("{n}-id")).collect();
        let metadata: CargoMetadata = serde_json::from_value(serde_json::json!({
            "packages": packages,
            "workspace_members": ids,
            "workspace_default_members": ["foo-id"],
        }))
        .unwrap();
        WorkspaceMembers::of(&metadata)
    }

    fn fixture() -> WorkspaceMembers {
        workspace(&[
            ("foo", "1.2.3", "/w/foo"),
            ("foo-client", "0.4.0-rc.1", "/w/my client"),
            ("meta", "1.2.3+hello", "/w/meta"),
        ])
    }

    #[test]
    fn an_operand_selects_the_members_cargo_would() {
        let ws = fixture();
        for (operand, members) in [
            ("foo", &["foo"][..]),
            ("foo@1", &["foo"]),
            ("foo@1.2", &["foo"]),
            ("foo@1.2.3", &["foo"]),
            ("foo:1.2.3", &["foo"]),
            ("foo@2", &[]),
            ("foo@1.2.4", &[]),
            // Build metadata counts only when the spec names it.
            ("meta@1.2.3", &["meta"]),
            ("meta@1.2.3+hello", &["meta"]),
            ("meta@1.2.3+bye", &[]),
            ("foo@1.2.3+hello", &[]),
            // A prerelease has to be asked for.
            ("foo-client", &["foo-client"]),
            ("foo-client@0.4.0", &[]),
            ("foo-client@0.4.0-rc.1", &["foo-client"]),
            // A member comes from its own directory and nowhere else.
            ("file:///w/foo", &["foo"]),
            ("file:///w/foo#1.2.3", &["foo"]),
            ("path+file:///w/foo#foo@1.2", &["foo"]),
            ("file://localhost/w/x/../foo#foo", &["foo"]),
            ("file:///w/my%20client#foo-client", &["foo-client"]),
            ("file:///elsewhere/foo", &[]),
            ("file:///w/foo?q#foo", &[]),
            ("https://example.com/foo#1.2.3", &[]),
            ("registry+https://example.com/index#foo@1.2.3", &[]),
            ("git+https://example.com/repo?rev=abc#foo", &[]),
            // Globs match names alone, in cargo's grammar.
            ("foo*", &["foo", "foo-client"]),
            ("fo?", &["foo"]),
            ("[fm]*", &["foo", "foo-client", "meta"]),
            ("[!f]*", &["meta"]),
            ("[^f]*", &["foo", "foo-client"]),
            ("{foo,meta}*", &[]),
            ("foo*@1.2.3", &[]),
            ("file:///w/foo*", &[]),
            // No spec, no glob.
            ("foo@", &[]),
            ("foo@^1", &[]),
            ("foo@>=1", &[]),
            ("foo[", &[]),
            ("", &[]),
        ] {
            let found: Vec<&str> = ws
                .matching(operand)
                .iter()
                .map(|m| m.name.as_str())
                .collect();
            assert_eq!(found, members, "{operand:?}");
        }
    }

    #[test]
    fn only_a_bare_name_is_plain_and_only_a_non_spec_is_a_glob() {
        for plain in ["foo", "foo-bar_2", "outer::inner"] {
            assert!(is_plain_name(plain) && !is_glob(plain), "{plain}");
        }
        for spec in [
            "foo@1",
            "outer::inner@1.0.0",
            "file:///w/foo",
            "file:///w/a[b]/foo#foo",
        ] {
            assert!(!is_plain_name(spec) && !is_glob(spec), "{spec}");
        }
        for glob in ["*", "fo?", "foo-[ab]", "foo]", "foo["] {
            assert!(!is_plain_name(glob) && is_glob(glob), "{glob}");
        }
    }

    #[test]
    fn operands_expand_to_each_member_once() {
        let ws = fixture();
        assert_eq!(
            ws.expand(&s(&["foo-client", "gone*", "foo@1", "foo*", "foo"])),
            ["foo-client", "gone*", "foo"]
        );
    }

    #[test]
    fn a_selection_reaches_members_and_reports_the_operands_that_reach_none() {
        let ws = fixture();
        let positive = PackageSelection::Packages(s(&["foo-*", "serde", "foo*", "meta@9"]));
        let selected = ws.selected(&positive);
        assert_eq!(selected.names(), ["foo-client", "foo"]);
        assert_eq!(selected.unmatched, ["serde", "meta@9"]);

        let less = PackageSelection::WorkspaceExcluding(s(&["foo-*", "gone", "meta@1"]));
        let selected = ws.selected(&less);
        assert_eq!(selected.names(), ["foo"]);
        assert!(selected.unmatched.is_empty());

        assert_eq!(ws.selected(&PackageSelection::Bare).names(), ["foo"]);
    }
}
