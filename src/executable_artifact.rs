//! Picking the executable a `cargo build --message-format=json` produced.
//!
//! Match the package IDs from discovery and the build's target kind and
//! name. Cargo decides which units to compile, including which bins meet
//! their required features. Test-profile units are skipped.
//!
//! Exactly one record may survive. Several do when one target is compiled
//! more than once in a build, as with several configured `build.target`s
//! or an artifact dependency on the same target. Several matches are an
//! error. A dependency build can also be the only match when the requested
//! bin's required features are off. Identifying that case requires Cargo to
//! mark the root compilation units in its artifact records.

use std::path::PathBuf;

use crate::cargo::metadata::PackageId;
use crate::error::DevError;

#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Default,
    Bin(&'a str),
    Example(&'a str),
}

impl<'a> Target<'a> {
    /// The Cargo target kind, also the name of its selection flag.
    pub(crate) fn named(self) -> Option<(&'static str, &'a str)> {
        match self {
            Self::Default => None,
            Self::Bin(name) => Some(("bin", name)),
            Self::Example(name) => Some(("example", name)),
        }
    }
}

pub(crate) enum Packages<'a> {
    /// Cargo's default members for the build directory, when metadata
    /// reports them. Cargo before 1.71 omitted this list.
    Default(Option<Vec<PackageId>>),
    Named {
        name: &'a str,
        /// Workspace discovery supplies the ID. A build that names its
        /// package only by name (`BuildConfig::release`) supplies none, and
        /// that name need not be a workspace member. Cargo's `pkgid`
        /// requires an existing lockfile and fetched dependencies, which
        /// a first build need not have.
        id: Option<PackageId>,
    },
}

impl Packages<'_> {
    fn matches(&self, id: &PackageId) -> bool {
        match self {
            Self::Default(ids) => ids.as_ref().is_none_or(|ids| ids.contains(id)),
            Self::Named { id: Some(want), .. } => want == id,
            Self::Named { name, id: None } => *name == package_name_from_id(&id.to_string()),
        }
    }
}

/// The package and target identities available before the build.
pub(crate) struct Selector<'a> {
    pub(crate) packages: Packages<'a>,
    pub(crate) target: Target<'a>,
}

#[derive(Clone, Debug)]
pub(crate) struct CargoExecutableArtifact {
    pub(crate) path: PathBuf,
    /// The record's `target.name`.
    pub(crate) target: String,
    /// The record's `features`: what cargo resolved for this unit.
    pub(crate) features: Vec<String>,
    /// The record's `fresh`: cargo reused the unit without compiling it.
    /// `None` when the record carries no boolean there.
    pub(crate) fresh: Option<bool>,
}

struct Record {
    package_id: PackageId,
    kinds: Vec<String>,
    artifact: CargoExecutableArtifact,
}

/// The one executable in cargo's JSON `stdout` that `selector` names.
pub(crate) fn find(
    stdout: &[u8],
    selector: &Selector<'_>,
) -> Result<CargoExecutableArtifact, DevError> {
    let records = parse(stdout)?;
    let (kind, target_name) = selector
        .target
        .named()
        .map_or(("bin", None), |(kind, name)| (kind, Some(name)));
    let mut candidates: Vec<&Record> = records
        .iter()
        .filter(|r| selector.packages.matches(&r.package_id))
        .filter(|r| r.kinds.iter().any(|k| k == kind))
        .filter(|r| target_name.is_none_or(|name| name == r.artifact.target))
        .collect();
    let what = if let Some(name) = target_name {
        format!("{kind} `{name}`")
    } else if let Packages::Named { name: package, .. } = &selector.packages {
        let mut names: Vec<&str> = candidates
            .iter()
            .copied()
            .map(|r| r.artifact.target.as_str())
            .collect();
        names.sort_unstable();
        names.dedup();
        // With `-p` alone, Cargo decides which declared bins have the
        // required features. Apply the package's preference to that set.
        match package_bin(&names, package) {
            Some(name) => {
                candidates.retain(|r| r.artifact.target == name);
                format!("bin `{name}` of package `{package}`")
            }
            None if names.is_empty() => format!("a bin of package `{package}`"),
            None => {
                return Err(DevError::Build(format!(
                    "package `{package}` built {} bins ({}) and none is named like it; name one with --bin",
                    names.len(),
                    names.join(", ")
                )));
            }
        }
    } else {
        "an executable".to_owned()
    };
    match candidates.as_slice() {
        [one] => Ok(one.artifact.clone()),
        [] if records.is_empty() => Err(DevError::Build("no executable in cargo output".into())),
        [] => Err(DevError::Build(format!(
            "cargo output has no executable for {what}; it reported {}",
            records
                .iter()
                .map(|r| format!("`{}`", r.artifact.target))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        many => Err(DevError::Build(format!(
            "cargo output has {} executables for {what}: {}. One target compiled several times \
             is ambiguous: several configured build targets (`build.target`, \
             `CARGO_BUILD_TARGET`) or an artifact dependency on it; build for a single target",
            many.len(),
            many.iter()
                .map(|r| crate::output::path(&r.artifact.path).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Every bin executable cargo's JSON `stdout` reports for the package `id`,
/// test-profile units skipped, one per executable path: what `cargo install
/// --path` builds for its root package. Exact package-ID equality keeps out a
/// dependency of the same name from another source or version.
pub(crate) fn package_bins(
    stdout: &[u8],
    id: &PackageId,
) -> Result<Vec<CargoExecutableArtifact>, DevError> {
    let mut out: Vec<CargoExecutableArtifact> = Vec::new();
    for record in parse(stdout)? {
        if &record.package_id != id || !record.kinds.iter().any(|k| k == "bin") {
            continue;
        }
        if !out.iter().any(|a| a.path == record.artifact.path) {
            out.push(record.artifact);
        }
    }
    Ok(out)
}

/// Which bin a selection naming only `package` means, given the package's
/// distinct bin names: its sole bin, else the one named like the package,
/// else none - an undecided choice the caller refuses, never settles by
/// order.
pub(crate) fn package_bin<'a>(names: &[&'a str], package: &str) -> Option<&'a str> {
    match names {
        [one] => Some(*one),
        _ => names.iter().copied().find(|n| *n == package),
    }
}

fn parse(stdout: &[u8]) -> Result<Vec<Record>, DevError> {
    let text = String::from_utf8_lossy(stdout);
    let mut records = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let line_number = line_index + 1;
        let val =
            crate::cargo_json::parse_cargo_json_line(line, line_number).map_err(DevError::Build)?;
        let Some(val) = val else {
            continue;
        };
        let Some(reason) = val.get("reason").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if reason != "compiler-artifact" {
            if val
                .get("executable")
                .is_some_and(|executable| !executable.is_null())
            {
                return Err(DevError::Build(format!(
                    "unexpected cargo JSON record `{reason}` with an executable on stdout line {line_number}"
                )));
            }
            continue;
        }
        let malformed = |what: &str| {
            DevError::Build(format!(
                "malformed compiler-artifact on cargo stdout line {line_number}: {what}"
            ))
        };
        let Some(executable) = val.get("executable") else {
            return Err(malformed("missing `executable`"));
        };
        if executable.is_null() {
            continue;
        }
        // The artifact protocol supplies only a JSON string for the path.
        // PathBuf preserves that spelling. Cargo would have to report native
        // bytes in a lossless field before we could recover them here.
        let Some(exe) = executable.as_str() else {
            return Err(malformed("`executable` is not a string or null"));
        };
        if exe.is_empty() {
            return Err(malformed("empty `executable`"));
        }
        let profile = val.get("profile");
        if profile
            .and_then(|p| p.get("test"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            continue;
        }
        let target = val.get("target");
        let name = target
            .and_then(|t| t.get("name"))
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| malformed("missing `target.name`"))?;
        let kinds = target
            .and_then(|t| t.get("kind"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| malformed("missing `target.kind`"))?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        let package_id = val
            .get("package_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| malformed("missing `package_id`"))?
            .into();
        let features = val
            .get("features")
            .and_then(serde_json::Value::as_array)
            .map(|features| {
                features
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let fresh = val.get("fresh").and_then(serde_json::Value::as_bool);
        records.push(Record {
            package_id,
            kinds,
            artifact: CargoExecutableArtifact {
                path: PathBuf::from(exe),
                target: name.to_owned(),
                features,
                fresh,
            },
        });
    }
    Ok(records)
}

/// Recover the package name when Cargo provided only an artifact ID.
/// A package selected by name alone is matched through it, and test output
/// uses it to label harnesses and diagnostics. Cargo before
/// 1.77 serialized IDs as `name version (source)`, including for pinned
/// toolchains. Keep that form as well as modern URL IDs.
pub(crate) fn package_name_from_id(id: &str) -> String {
    if let Some((name, _)) = id.split_once(' ') {
        return name.to_owned();
    }
    if let Some((base, fragment)) = id.rsplit_once('#') {
        if let Some((name, _)) = fragment.rsplit_once('@') {
            return name.to_owned();
        }
        // A bare version fragment implies the name from the URL path.
        let path = base.split_once('?').map_or(base, |(path, _)| path);
        let path = path.trim_end_matches('/');
        return path.rsplit('/').next().unwrap_or(path).to_owned();
    }
    id.to_owned()
}

#[cfg(test)]
mod tests {
    use super::{Packages, Selector, Target, find};

    fn record(id: &str, kind: &str, name: &str, path: &str, test: bool) -> String {
        format!(
            r#"{{"reason":"compiler-artifact","package_id":"{id}","target":{{"name":"{name}","kind":["{kind}"]}},"profile":{{"test":{test}}},"features":[],"executable":"{path}"}}"#
        )
    }

    fn stdout(records: &[String]) -> Vec<u8> {
        records.join("\n").into_bytes()
    }

    const APP: &str = "path+file:///w/app#0.1.0";
    const ENGINE2: &str = "path+file:///w/engine#engine@2.0.0";
    const ENGINE1: &str = "registry+https://github.com/rust-lang/crates.io-index#engine@1.0.0";

    fn sel<'a>(package: Option<(&'a str, &str)>, target: Target<'a>) -> Selector<'a> {
        Selector {
            packages: match package {
                Some((name, id)) => Packages::Named {
                    name,
                    id: Some(id.into()),
                },
                None => Packages::Default(None),
            },
            target,
        }
    }

    #[test]
    fn one_target_built_for_two_compile_targets_is_refused() {
        let out = stdout(&[
            record(
                APP,
                "bin",
                "app",
                "/w/target/x86_64-unknown-linux-gnu/debug/app",
                false,
            ),
            record(
                APP,
                "bin",
                "app",
                "/w/target/aarch64-unknown-linux-gnu/debug/app",
                false,
            ),
        ]);
        let err = find(&out, &sel(Some(("app", APP)), Target::Bin("app")))
            .expect_err("refused")
            .to_string();
        assert!(err.contains("2 executables for bin `app`"), "{err}");
        assert!(err.contains("build.target"), "{err}");
        let err = find(&out, &sel(Some(("app", APP)), Target::Default))
            .expect_err("refused")
            .to_string();
        assert!(err.contains("2 executables"), "{err}");
    }

    #[test]
    fn bin_and_example_sharing_a_stem_resolve_by_kind() {
        let out = stdout(&[
            record(APP, "bin", "demo", "/w/target/debug/demo", false),
            record(
                APP,
                "example",
                "demo",
                "/w/target/debug/examples/demo",
                false,
            ),
        ]);
        let ex = find(&out, &sel(Some(("app", APP)), Target::Example("demo"))).expect("selected");
        assert!(ex.path.ends_with("examples/demo"));
        let bin = find(&out, &sel(Some(("app", APP)), Target::Bin("demo"))).expect("selected");
        assert!(bin.path.ends_with("debug/demo"));
    }

    #[test]
    fn package_identity_excludes_other_versions_and_sources() {
        // The requested package's sole bin is `worker`; a dependency of the
        // same name but another version supplies a bin named like the package.
        let out = stdout(&[
            record(ENGINE2, "bin", "worker", "/w/target/debug/worker", false),
            record(
                ENGINE1,
                "bin",
                "engine",
                "/w/target/debug/deps/engine",
                false,
            ),
        ]);
        let got = find(&out, &sel(Some(("engine", ENGINE2)), Target::Default)).expect("selected");
        assert_eq!(got.target, "worker");
    }

    #[test]
    fn package_only_prefers_the_bin_named_like_the_package_and_refuses_otherwise() {
        let out = stdout(&[
            record(APP, "bin", "helper", "/w/target/debug/helper", false),
            record(APP, "bin", "app", "/w/target/debug/app", false),
        ]);
        assert_eq!(
            find(&out, &sel(Some(("app", APP)), Target::Default))
                .expect("selected")
                .target,
            "app"
        );
        let out = stdout(&[
            record(APP, "bin", "helper", "/w/target/debug/helper", false),
            record(APP, "bin", "other", "/w/target/debug/other", false),
        ]);
        let err = find(&out, &sel(Some(("app", APP)), Target::Default))
            .expect_err("refused")
            .to_string();
        assert!(err.contains("none is named like it"), "{err}");
    }

    #[test]
    fn default_member_filter_skips_dependency_and_test_units() {
        let app = "path+file:///w/app-cli#0.1.0";
        let out = stdout(&[
            record(app, "bin", "cli", "/w/target/debug/cli", false),
            record(
                "path+file:///w/tools#0.1.0",
                "bin",
                "helper",
                "/w/target/debug/helper",
                false,
            ),
            record(app, "bin", "cli", "/w/target/debug/deps/cli-abc", true),
        ]);
        let selector = Selector {
            packages: Packages::Default(Some(vec![app.into()])),
            target: Target::Default,
        };
        assert_eq!(find(&out, &selector).expect("selected").target, "cli");
    }

    #[test]
    fn package_bins_keep_the_root_package_bins_only() {
        let out = stdout(&[
            record(ENGINE2, "bin", "worker", "/w/target/debug/worker", false),
            record(ENGINE2, "bin", "worker", "/w/target/debug/worker", false),
            record(ENGINE2, "lib", "engine", "/w/target/debug/x", false),
            record(ENGINE2, "bin", "worker", "/w/target/debug/deps/w-1", true),
            record(ENGINE1, "bin", "engine", "/w/target/debug/engine", false),
        ]);
        let bins = super::package_bins(&out, &ENGINE2.into()).expect("parsed");
        let names: Vec<&str> = bins.iter().map(|b| b.target.as_str()).collect();
        assert_eq!(names, ["worker"]);
    }

    #[test]
    fn no_selector_needs_exactly_one_executable() {
        let one = stdout(&[record(APP, "bin", "app", "/w/target/release/app", false)]);
        assert_eq!(
            find(&one, &sel(None, Target::Default))
                .expect("selected")
                .target,
            "app"
        );
        let two = stdout(&[
            record(APP, "bin", "app", "/w/target/release/app", false),
            record(APP, "bin", "b", "/w/target/release/b", false),
        ]);
        assert!(find(&two, &sel(None, Target::Default)).is_err());
        let err = find(b"", &sel(None, Target::Default))
            .expect_err("refused")
            .to_string();
        assert!(err.contains("no executable"), "{err}");
    }
}
