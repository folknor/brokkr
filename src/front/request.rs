//! From cargo's command line to a front end request.
//!
//! Callers keep describing a build in cargo's flags, since that is what they
//! forward for the user and what a failure report shows. Two flags are
//! brokkr's own, and say what `-p` can't: which packages resolve together.
//!
//! - `--resolve=workspace`: every member. `-p` only picks what is compiled.
//! - `--resolve=group` with a `--group=PACKAGE` for each: exactly these, and
//!   `-p` picks among them.
//! - neither: the packages named by `-p`, as cargo has it.

use std::path::{Path, PathBuf};

use brokkr_build_plan::{
    Action, Domain, Members, Messages, Names, Operation, Request, Select, Targets,
};

use crate::cargo::packages::{PackageSelection, WorkspaceMembers};
use crate::error::DevError;

pub(crate) const RESOLVE_WORKSPACE: &str = "--resolve=workspace";
pub(crate) const RESOLVE_GROUP: &str = "--resolve=group";
pub(crate) const GROUP: &str = "--group=";

#[derive(Default)]
struct Parsed {
    workspace_domain: bool,
    group_domain: bool,
    group: Vec<String>,
    packages: Vec<String>,
    all_packages: bool,
    exclude: Vec<String>,
    lib: bool,
    bins: Kind,
    examples: Kind,
    tests: Kind,
    benches: Kind,
    all_targets: bool,
    doc: bool,
    private_items: bool,
    rest: Vec<String>,
}

/// One of cargo's `--NAMEs` and `--NAME X` pairs.
#[derive(Default)]
struct Kind {
    all: bool,
    names: Vec<String>,
}

impl Kind {
    fn given(&self) -> bool {
        self.all || !self.names.is_empty()
    }

    fn names(self) -> Names {
        if self.all {
            Names::All
        } else {
            Names::Only(self.names)
        }
    }
}

/// Whether `args` start a build the front end does.
pub(super) fn is_build(args: &[&str]) -> bool {
    matches!(
        args.first(),
        Some(&("build" | "check" | "clippy" | "doc" | "test"))
    )
}

/// The request `args` stand for, run in `cwd`. Its paths are still to fill in.
pub(super) fn parse(
    args: &[&str],
    cwd: &Path,
    workspace: &WorkspaceMembers,
) -> Result<Request, DevError> {
    let mut request = Request {
        manifest_path: PathBuf::new(),
        target_dir: PathBuf::new(),
        domain: Domain {
            members: Members::Workspace,
            features: Vec::new(),
            all_features: false,
            no_default_features: false,
            platforms: Vec::new(),
            profile: None,
        },
        operation: Operation::Build,
        targets: Targets::Default,
        select: Vec::new(),
        action: Action::Compile,
        messages: Messages::Human,
        jobs: None,
        keep_going: false,
        locked: false,
        offline: false,
        config: Vec::new(),
        unstable: Vec::new(),
        plan: PathBuf::new(),
        outcome: PathBuf::new(),
    };
    let mut parsed = Parsed::default();
    read_flags(args, &mut request, &mut parsed)?;
    if request.manifest_path.as_os_str().is_empty() {
        request.manifest_path = manifest(cwd)?;
    }
    (request.domain.members, request.select) = packages(&parsed, workspace)?;
    request.operation = match args.first() {
        Some(&"test") if parsed.doc => Operation::Doctest,
        Some(&"test") => Operation::Test,
        Some(&"check") => Operation::Check,
        Some(&"clippy") => Operation::Clippy {
            args: std::mem::take(&mut parsed.rest),
        },
        Some(&"doc") => Operation::Doc {
            diagnostics: true,
            private_items: parsed.private_items,
        },
        _ => Operation::Build,
    };
    request.targets = targets(parsed);
    Ok(request)
}

fn read_flags(args: &[&str], request: &mut Request, parsed: &mut Parsed) -> Result<(), DevError> {
    let mut args = args.iter().copied().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.rest = args.map(str::to_owned).collect();
            break;
        }
        if let Some(name) = arg.strip_prefix(GROUP) {
            parsed.group.push(name.to_owned());
            continue;
        }
        let (flag, mut inline) = split(arg);
        let mut value = || {
            inline
                .take()
                .map(str::to_owned)
                .or_else(|| args.next().map(str::to_owned))
                .ok_or_else(|| DevError::Config(format!("cargo's `{flag}` needs a value")))
        };
        match flag {
            "-p" | "--package" => parsed.packages.push(value()?),
            "--exclude" => parsed.exclude.push(value()?),
            "-F" | "--features" => request.domain.features.push(value()?),
            "--target" => request.domain.platforms.push(value()?),
            "--profile" => request.domain.profile = Some(value()?),
            "--config" => request.config.push(value()?),
            "-Z" => request.unstable.push(value()?),
            "--manifest-path" => request.manifest_path = value()?.into(),
            "--target-dir" => request.target_dir = value()?.into(),
            "--bin" => parsed.bins.names.push(value()?),
            "--example" => parsed.examples.names.push(value()?),
            "--test" => parsed.tests.names.push(value()?),
            "--bench" => parsed.benches.names.push(value()?),
            "-j" | "--jobs" => {
                let jobs = value()?;
                request.jobs = Some(jobs.parse().map_err(|_| {
                    DevError::Config(format!("cargo's `--jobs` takes a number, not `{jobs}`"))
                })?);
            }
            "--message-format" => {
                request.messages = if value()?.starts_with("json") {
                    Messages::Json
                } else {
                    Messages::Human
                };
            }
            "--color" => drop(value()?),
            _ => read_switch(arg, request, parsed)?,
        }
    }
    Ok(())
}

fn read_switch(arg: &str, request: &mut Request, parsed: &mut Parsed) -> Result<(), DevError> {
    match arg {
        RESOLVE_WORKSPACE => parsed.workspace_domain = true,
        RESOLVE_GROUP => parsed.group_domain = true,
        "--workspace" | "--all" => parsed.all_packages = true,
        "--all-features" => request.domain.all_features = true,
        "--no-default-features" => request.domain.no_default_features = true,
        "-r" | "--release" => request.domain.profile = Some("release".to_owned()),
        "--lib" => parsed.lib = true,
        "--bins" => parsed.bins.all = true,
        "--examples" => parsed.examples.all = true,
        "--tests" => parsed.tests.all = true,
        "--benches" => parsed.benches.all = true,
        "--all-targets" => parsed.all_targets = true,
        "--doc" | "--doctests" => parsed.doc = true,
        "--document-private-items" => parsed.private_items = true,
        "--keep-going" => request.keep_going = true,
        "--locked" => request.locked = true,
        "--offline" => request.offline = true,
        "--frozen" => {
            request.locked = true;
            request.offline = true;
        }
        // What the front end always does, or what only running tests reads.
        "--no-run" | "--no-deps" | "--no-fail-fast" | "-v" | "-vv" | "--verbose" | "-q"
        | "--quiet" => {}
        name if !name.starts_with('-') => {}
        other => {
            return Err(DevError::Config(format!(
                "brokkr's cargo front end doesn't take `{other}`"
            )));
        }
    }
    Ok(())
}

/// A flag and the value attached to it, in both of cargo's spellings.
fn split(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        return match arg.split_once('=') {
            Some((RESOLVE, _)) | None => (arg, None),
            Some((flag, value)) => (flag, Some(value)),
        };
    }
    match arg.split_at_checked(2) {
        Some((flag @ ("-p" | "-F" | "-j" | "-Z"), rest)) if !rest.is_empty() => {
            (flag, Some(rest.strip_prefix('=').unwrap_or(rest)))
        }
        _ => (arg, None),
    }
}

const RESOLVE: &str = "--resolve";

fn targets(parsed: Parsed) -> Targets {
    if parsed.all_targets {
        return Targets::All;
    }
    let named = parsed.lib
        || parsed.bins.given()
        || parsed.examples.given()
        || parsed.tests.given()
        || parsed.benches.given();
    if parsed.doc || !named {
        return Targets::Default;
    }
    Targets::Only {
        lib: parsed.lib,
        bins: parsed.bins.names(),
        examples: parsed.examples.names(),
        tests: parsed.tests.names(),
        benches: parsed.benches.names(),
    }
}

/// The packages that resolve together, and those of them to compile.
fn packages(
    parsed: &Parsed,
    workspace: &WorkspaceMembers,
) -> Result<(Members, Vec<Select>), DevError> {
    let reached = |selection: PackageSelection| -> Vec<String> {
        let names = workspace.selected(&selection).names();
        names.into_iter().map(str::to_owned).collect()
    };
    let every = reached(PackageSelection::WorkspaceExcluding(Vec::new()));
    let chosen = if !parsed.packages.is_empty() {
        named(&parsed.packages, workspace)?
    } else if parsed.all_packages {
        reached(PackageSelection::WorkspaceExcluding(parsed.exclude.clone()))
    } else if parsed.group_domain {
        named(&parsed.group, workspace)?
    } else {
        reached(PackageSelection::Bare)
    };
    // An empty selection is all of the domain to the front end.
    if chosen.is_empty() {
        return Err(DevError::Config(
            "the selection leaves no package of this workspace to build".into(),
        ));
    }
    let whole = |of: &[String]| of.iter().all(|name| chosen.contains(name));
    let select = |of: &[String]| {
        if whole(of) {
            return Vec::new();
        }
        chosen
            .iter()
            .map(|package| Select {
                package: package.clone(),
                target: None,
            })
            .collect()
    };
    if parsed.workspace_domain {
        return Ok((Members::Workspace, select(&every)));
    }
    if !parsed.group_domain {
        return Ok(if whole(&every) {
            (Members::Workspace, Vec::new())
        } else {
            (Members::Only(chosen), Vec::new())
        });
    }
    let group = named(&parsed.group, workspace)?;
    if let Some(outside) = chosen.iter().find(|name| !group.contains(name)) {
        return Err(DevError::Config(format!(
            "`{outside}` is not in the group {}",
            group.join(", ")
        )));
    }
    let selected = select(&group);
    Ok((Members::Only(group), selected))
}

/// The members `operands` name, each once.
fn named(operands: &[String], members: &WorkspaceMembers) -> Result<Vec<String>, DevError> {
    let found = members.matching_any(operands);
    if let Some(unknown) = found.unmatched.first() {
        return Err(DevError::Config(format!(
            "`{unknown}` matches no package of this workspace"
        )));
    }
    let mut names: Vec<String> = Vec::new();
    for name in found.names() {
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The manifest cargo would find from `cwd`.
fn manifest(cwd: &Path) -> Result<PathBuf, DevError> {
    cwd.ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|path| path.is_file())
        .ok_or_else(|| {
            DevError::Config(format!(
                "no Cargo.toml in {} or above it",
                crate::output::path(cwd)
            ))
        })
}

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::unwrap_used, clippy::unwrap_in_result)]
    use super::*;

    pub(in crate::front) fn request(args: &[&str]) -> Result<Request, DevError> {
        let package =
            |name: &str| serde_json::json!({"id": name, "name": name, "version": "0.1.0"});
        let metadata = serde_json::from_value(serde_json::json!({
            "packages": [package("a"), package("b"), package("c")],
            "workspace_members": ["a", "b", "c"],
            "workspace_default_members": ["a", "b"],
        }))
        .unwrap();
        let workspace = WorkspaceMembers::of(&metadata);
        let mut full = args.to_vec();
        full.splice(1..1, ["--manifest-path", "/w/Cargo.toml"]);
        parse(&full, Path::new("/w"), &workspace)
    }

    fn members(args: &[&str]) -> (Members, Vec<String>) {
        let request = request(args).unwrap();
        let select = request.select.into_iter().map(|s| s.package).collect();
        (request.domain.members, select)
    }

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a_selection_never_changes_what_resolves_together() {
        let group = ["test", RESOLVE_GROUP, "--group=a", "--group=c"];
        for (args, domain, selected) in [
            (
                &["test", RESOLVE_WORKSPACE, "-p", "c"][..],
                Members::Workspace,
                &["c"][..],
            ),
            (
                &["test", RESOLVE_WORKSPACE, "--workspace"],
                Members::Workspace,
                &[],
            ),
            // Cargo's default members, of a workspace that has fewer of them.
            (
                &["test", RESOLVE_WORKSPACE],
                Members::Workspace,
                &["a", "b"],
            ),
            (
                &["test", RESOLVE_WORKSPACE, "--workspace", "--exclude", "a"],
                Members::Workspace,
                &["b", "c"],
            ),
            (&group, Members::Only(list(&["a", "c"])), &[]),
            (
                &[&group[..], &["-p", "c"]].concat(),
                Members::Only(list(&["a", "c"])),
                &["c"],
            ),
            (&["test", "-p", "b"], Members::Only(list(&["b"])), &[]),
        ] {
            assert_eq!(members(args), (domain, list(selected)), "{args:?}");
        }
        assert!(request(&[&group[..], &["-p", "b"]].concat()).is_err());
        assert!(request(&["test", "-p", "nope"]).is_err());
        let mut none = vec!["test", RESOLVE_WORKSPACE, "--workspace"];
        none.extend(["--exclude", "a", "--exclude", "b", "--exclude", "c"]);
        assert!(request(&none).is_err());
    }

    #[test]
    fn flags_are_read_in_every_spelling_cargo_has() {
        let request = request(&[
            "test",
            "--no-run",
            "--message-format=json",
            "-pa",
            "--features",
            "x,b/y",
            "-Fz",
            "--no-default-features",
            "--release",
            "--target=t",
            "--config",
            "k=1",
            "-Zq",
            "--lib",
            "--test",
            "cli",
            "a_name",
        ])
        .unwrap();
        assert_eq!(request.operation, Operation::Test);
        assert_eq!(request.messages, Messages::Json);
        assert_eq!(request.domain.features, ["x,b/y", "z"]);
        assert_eq!(request.domain.profile.as_deref(), Some("release"));
        assert_eq!(request.domain.platforms, ["t"]);
        assert_eq!(
            (&request.config[..], &request.unstable[..]),
            (&["k=1".to_owned()][..], &["q".to_owned()][..])
        );
        let Targets::Only {
            lib, tests, bins, ..
        } = request.targets
        else {
            unreachable!("named targets are a selection")
        };
        assert!(lib);
        assert_eq!(tests, Names::Only(vec!["cli".to_owned()]));
        assert_eq!(bins, Names::Only(Vec::new()));
    }

    #[test]
    fn operations_take_their_own_arguments_and_unknown_flags_are_refused() {
        let clippy = request(&["clippy", "--all-targets", "--", "-A", "l"]).unwrap();
        assert_eq!(
            clippy.operation,
            Operation::Clippy {
                args: list(&["-A", "l"])
            }
        );
        assert_eq!(clippy.targets, Targets::All);
        assert_eq!(
            request(&["test", "--doc"]).unwrap().operation,
            Operation::Doctest
        );
        let error = request(&["test", "--unit-graph"]).unwrap_err().to_string();
        assert!(error.contains("--unit-graph"), "{error}");
    }
}
